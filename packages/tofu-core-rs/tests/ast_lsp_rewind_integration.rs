//! Integration & micro-benchmark test suite for Wave R2-F:
//! 1. Pure-Rust multi-language structural AST parser (`ast_parser`) & cap-free `repo_map`
//! 2. Semantic LSP refactoring (`rename`, `code_action`) & `call_hierarchy_{incoming,outgoing}`
//!    (both live JSON-RPC stdio server and pure-Rust AST fallbacks)
//! 3. Zero-interference shadow-git `workspace_checkpoint`, `workspace_diff`, `workspace_rewind`
//!    in both real Git repositories and non-Git workspaces + `ProductionToolPort` wiring.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::ports::ToolPort;
use tofu_core_rs::engine::tools::ast_parser::{parse_file, CLikeFlavor, Language, SymbolKind};
use tofu_core_rs::engine::tools::checkpoint_git::{
    tool_workspace_checkpoint, tool_workspace_diff, tool_workspace_rewind,
};
use tofu_core_rs::engine::tools::fs_ops::FileEditMutex;
use tofu_core_rs::engine::tools::lsp::{
    discover_lsp_server_with_tmp_roots, is_session_warm_or_spawning, post_edit_instant_diagnostics,
    post_edit_lsp_status, prune_lsp_sessions, register_warm_session_with_command,
    tool_code_symbols, tool_code_symbols_with_server_command, PostEditLspStatus,
};
use tofu_core_rs::engine::tools::repo_map::{
    ast_cache_parse_count, index_workspace_ast, prune_ast_caches, search_workspace_symbols,
    tool_repo_map,
};
use tofu_core_rs::engine::tools::search::tool_grep_search;
use tofu_core_rs::engine::tools::surface::{
    advertise_role_tools, deferred_role_tool_specs, reconcile_turn_tool_surface_with_deferred,
    ToolSurfaceOptions,
};
use tofu_core_rs::engine::tools::{ProductionToolPort, SessionRole};
use tofu_core_rs::engine::types::{EffectClass, ToolCall, ToolRun};

fn temp_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "{prefix}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

// ── 1. Multi-language AST + Cap-Free Repo Map + Real Benchmark ───────────────

#[test]
fn ast_parser_covers_all_languages_without_string_or_comment_leakage() {
    // Kotlin + nested block comments
    let kt = r#"
import kotlin.collections.List

/* outer /* nested fun fakeNested() {} */ class FakeComment {} */
class OrderService {
    suspend fun processOrder(id: String): Boolean {
        val text = """fun fakeTriple() {}"""
        return validateOrder(id)
    }
}
"#;
    let kt_parsed = parse_file(kt, Language::CLike(CLikeFlavor::Kotlin));
    let kt_names: Vec<&str> = kt_parsed.symbols.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(kt_names, vec!["OrderService", "processOrder"]);
    assert_eq!(
        kt_parsed.symbols[1].qualified_name,
        "OrderService.processOrder"
    );
    assert!(kt_parsed
        .references
        .iter()
        .any(|r| r.name == "validateOrder" && r.is_call));
    assert!(!kt_parsed.references.iter().any(|r| r.name == "fakeTriple"));

    // Java + annotations + interface + class + methods
    let java = r#"
import java.util.List;

public interface Storage {
    void flush();
}

public class DiskStorage implements Storage {
    @Override
    public void flush() {
        syncDisk();
    }
}
"#;
    let java_parsed = parse_file(java, Language::CLike(CLikeFlavor::Java));
    assert!(java_parsed
        .symbols
        .iter()
        .any(|s| s.name == "Storage" && s.kind == SymbolKind::Interface));
    assert!(java_parsed
        .symbols
        .iter()
        .any(|s| s.qualified_name == "DiskStorage.flush" && s.kind == SymbolKind::Method));
    assert!(java_parsed
        .imports
        .iter()
        .any(|e| e.raw_path == "java.util.List"));

    // C++ raw strings + template + out-of-line method
    let cpp = r#"
#include "engine/core.hpp"
namespace runtime {
template<typename T>
class Queue {
public:
    void push(const T& item) {
        auto s = R"delim(class FakeRaw {}; void fakeFn() {})delim";
        enqueue_raw(item);
    }
};
void Queue::drain() {
    clear_all();
}
}
"#;
    let cpp_parsed = parse_file(cpp, Language::CLike(CLikeFlavor::CCpp));
    assert!(cpp_parsed
        .symbols
        .iter()
        .any(|s| s.qualified_name == "runtime::Queue::push"));
    assert!(cpp_parsed
        .symbols
        .iter()
        .any(|s| s.qualified_name == "runtime::Queue::drain"));
    assert!(!cpp_parsed.symbols.iter().any(|s| s.name.contains("Fake")));

    // Swift protocol + extension + func + init
    let swift = r#"
import Foundation

protocol Runner {
    func start()
}

extension Engine: Runner {
    init(name: String) {}
    func start() {
        boot()
    }
}
"#;
    let swift_parsed = parse_file(swift, Language::CLike(CLikeFlavor::Swift));
    assert!(swift_parsed
        .symbols
        .iter()
        .any(|s| s.name == "Runner" && s.kind == SymbolKind::Interface));
    assert!(swift_parsed
        .symbols
        .iter()
        .any(|s| s.qualified_name == "Engine.start" && s.kind == SymbolKind::Method));
}

#[test]
fn repo_map_benchmark_on_real_tools_tree_has_zero_truncation_and_high_throughput() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let tools_dir = manifest_dir.join("src/engine/tools");
    assert!(
        tools_dir.is_dir(),
        "expected tools dir at {}",
        tools_dir.display()
    );

    let t0 = Instant::now();
    let indexed = index_workspace_ast(&manifest_dir, &tools_dir, None);
    let parse_elapsed = t0.elapsed();

    let total_bytes: usize = indexed.iter().map(|f| f.source.len()).sum();
    let total_symbols: usize = indexed.iter().map(|f| f.parsed.symbols.len()).sum();
    let total_imports: usize = indexed.iter().map(|f| f.parsed.imports.len()).sum();
    let total_refs: usize = indexed.iter().map(|f| f.parsed.references.len()).sum();
    let max_symbols_in_one_file = indexed
        .iter()
        .map(|f| f.parsed.symbols.len())
        .max()
        .unwrap_or(0);

    let t1 = Instant::now();
    let (map_out, is_err) = tool_repo_map(&manifest_dir, &json!({"path": "src/engine/tools"}));
    let full_map_elapsed = t1.elapsed();
    assert!(!is_err, "{map_out}");
    assert!(
        !map_out.contains("[truncated"),
        "repo_map must not silently truncate output"
    );
    // Verify files with > 80 symbols are NOT capped at 80 and output exceeds legacy 32KB cap
    assert!(
        max_symbols_in_one_file > 80,
        "expected large real Rust files to exceed legacy 80-symbol cap, max={max_symbols_in_one_file}"
    );
    assert!(
        map_out.len() > 32_000,
        "expected full repo_map output to exceed legacy 32KB cutoff without truncation, got {} B",
        map_out.len()
    );
    // Verify explicit caller `max_files` is respected when supplied
    let (limited_out, limited_err) = tool_repo_map(
        &manifest_dir,
        &json!({"path": "src/engine/tools", "max_files": 5}),
    );
    assert!(!limited_err, "{limited_out}");
    let file_header_count = limited_out
        .lines()
        .filter(|l| l.starts_with("src/engine/tools/") && l.ends_with(':'))
        .count();
    assert_eq!(file_header_count, 5, "{limited_out}");

    let mb_per_sec = if parse_elapsed.as_secs_f64() > 0.0 {
        (total_bytes as f64 / (1024.0 * 1024.0)) / parse_elapsed.as_secs_f64()
    } else {
        0.0
    };
    println!(
        "AST_BENCH src/engine/tools: files={} bytes={} symbols={} max_syms_per_file={} imports={} refs={} parse_ms={:.2} throughput_mbs={:.2} full_repo_map_ms={:.2} output_bytes={}",
        indexed.len(),
        total_bytes,
        total_symbols,
        max_symbols_in_one_file,
        total_imports,
        total_refs,
        parse_elapsed.as_secs_f64() * 1000.0,
        mb_per_sec,
        full_map_elapsed.as_secs_f64() * 1000.0,
        map_out.len(),
    );
}

// ── 2. Semantic LSP Refactoring & Call Hierarchy (Live Mock Server + AST) ────

#[cfg(unix)]
#[test]
fn live_mock_lsp_supports_atomic_multifile_rename_confinement_code_action_and_call_hierarchy() {
    use std::os::unix::fs::PermissionsExt;

    let ws = temp_dir("tofu-r2f-lsp-live");
    fs::create_dir_all(ws.join("src")).unwrap();
    let lib_rs = ws.join("src/lib.rs");
    let use_rs = ws.join("src/caller.rs");
    let old_mod_rs = ws.join("src/old_mod.rs");
    let obsolete_rs = ws.join("src/obsolete.rs");
    fs::write(
        &lib_rs,
        "pub fn compute_alpha(x: i32) -> i32 {\n    helper_beta(x)\n}\npub fn helper_beta(x: i32) -> i32 { x + 1 }\n",
    )
    .unwrap();
    fs::write(
        &use_rs,
        "use crate::compute_alpha;\npub fn run() -> i32 { compute_alpha(41) }\n",
    )
    .unwrap();
    fs::write(&old_mod_rs, "// moved module\n").unwrap();
    fs::write(&obsolete_rs, "// delete me\n").unwrap();

    let canonical_ws = fs::canonicalize(&ws).unwrap();
    let lib_uri = format!("file://{}", fs::canonicalize(&lib_rs).unwrap().display());
    let use_uri = format!("file://{}", fs::canonicalize(&use_rs).unwrap().display());
    let old_uri = format!(
        "file://{}",
        fs::canonicalize(&old_mod_rs).unwrap().display()
    );
    let new_uri = format!("file://{}/src/new_mod.rs", canonical_ws.display());
    let created_uri = format!("file://{}/src/generated_note.rs", canonical_ws.display());
    let del_uri = format!(
        "file://{}",
        fs::canonicalize(&obsolete_rs).unwrap().display()
    );
    let escape_uri = "file:///tmp/tofu_lsp_escape_forbidden.rs";

    let server_script = ws.join("mock_lsp_full.sh");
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
    if [ -z "$line" ]; then
      break
    fi
    case "$line" in
      Content-Length:*|content-length:*)
        cl=$(printf '%s' "${{line#*:}}" | tr -d ' ')
        ;;
    esac
  done
  if [ -z "$cl" ]; then
    return 1
  fi
  head -c "$cl"
}}
extract_id() {{
  printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'
}}
while body=$(read_msg); do
  id=$(extract_id "$body")
  case "$body" in
    *'"method":"initialize"'*)
      send_msg "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"capabilities\":{{\"renameProvider\":{{\"prepareProvider\":true}},\"codeActionProvider\":{{\"resolveProvider\":true}},\"callHierarchyProvider\":true}}}}}}"
      ;;
    *'"method":"textDocument/prepareRename"'*)
      send_msg "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"range\":{{\"start\":{{\"line\":0,\"character\":7}},\"end\":{{\"line\":0,\"character\":20}}}},\"placeholder\":\"compute_alpha\"}}}}"
      ;;
    *'"method":"textDocument/rename"'*'"newName":"escape_attack"'*)
      send_msg "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"changes\":{{\"{lib_uri}\":[{{\"range\":{{\"start\":{{\"line\":0,\"character\":7}},\"end\":{{\"line\":0,\"character\":20}}}},\"newText\":\"escape_attack\"}}],\"{escape_uri}\":[{{\"range\":{{\"start\":{{\"line\":0,\"character\":0}},\"end\":{{\"line\":0,\"character\":0}}}},\"newText\":\"pwned\"}}]}}}}}}"
      ;;
    *'"method":"textDocument/rename"'*)
      send_msg "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"documentChanges\":[{{\"textDocument\":{{\"uri\":\"{lib_uri}\",\"version\":1}},\"edits\":[{{\"range\":{{\"start\":{{\"line\":0,\"character\":7}},\"end\":{{\"line\":0,\"character\":20}}}},\"newText\":\"compute_omega\"}}]}},{{\"textDocument\":{{\"uri\":\"{use_uri}\",\"version\":1}},\"edits\":[{{\"range\":{{\"start\":{{\"line\":0,\"character\":11}},\"end\":{{\"line\":0,\"character\":24}}}},\"newText\":\"compute_omega\"}},{{\"range\":{{\"start\":{{\"line\":1,\"character\":22}},\"end\":{{\"line\":1,\"character\":35}}}},\"newText\":\"compute_omega\"}}]}},{{\"kind\":\"create\",\"uri\":\"{created_uri}\",\"options\":{{\"overwrite\":true}}}},{{\"textDocument\":{{\"uri\":\"{created_uri}\",\"version\":1}},\"edits\":[{{\"range\":{{\"start\":{{\"line\":0,\"character\":0}},\"end\":{{\"line\":0,\"character\":0}}}},\"newText\":\"// created by rename\\n\"}}]}},{{\"kind\":\"rename\",\"oldUri\":\"{old_uri}\",\"newUri\":\"{new_uri}\"}},{{\"kind\":\"delete\",\"uri\":\"{del_uri}\"}}]}}}}"
      ;;
    *'"method":"textDocument/codeAction"'*)
      send_msg "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[{{\"title\":\"Convert return to inline\",\"kind\":\"refactor.rewrite\",\"isPreferred\":true,\"data\":\"resolve-me\"}},{{\"title\":\"Add doc comment\",\"kind\":\"quickfix\",\"edit\":{{\"changes\":{{\"{lib_uri}\":[{{\"range\":{{\"start\":{{\"line\":0,\"character\":0}},\"end\":{{\"line\":0,\"character\":0}}}},\"newText\":\"/// Auto doc\\n\"}}]}}}}}}]}}"
      ;;
    *'"method":"codeAction/resolve"'*)
      send_msg "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"title\":\"Convert return to inline\",\"kind\":\"refactor.rewrite\",\"edit\":{{\"changes\":{{\"{lib_uri}\":[{{\"range\":{{\"start\":{{\"line\":0,\"character\":0}},\"end\":{{\"line\":0,\"character\":0}}}},\"newText\":\"// resolved refactor\\n\"}}]}}}}}}}}"
      ;;
    *'"method":"textDocument/prepareCallHierarchy"'*)
      send_msg "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[{{\"name\":\"compute_omega\",\"kind\":12,\"uri\":\"{lib_uri}\",\"range\":{{\"start\":{{\"line\":0,\"character\":0}},\"end\":{{\"line\":2,\"character\":1}}}},\"selectionRange\":{{\"start\":{{\"line\":0,\"character\":7}},\"end\":{{\"line\":0,\"character\":20}}}}}}]}}"
      ;;
    *'"method":"callHierarchy/incomingCalls"'*)
      send_msg "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[{{\"from\":{{\"name\":\"run\",\"kind\":12,\"uri\":\"{use_uri}\",\"range\":{{\"start\":{{\"line\":1,\"character\":0}},\"end\":{{\"line\":1,\"character\":40}}}},\"selectionRange\":{{\"start\":{{\"line\":1,\"character\":7}},\"end\":{{\"line\":1,\"character\":10}}}}}},\"fromRanges\":[{{\"start\":{{\"line\":1,\"character\":22}},\"end\":{{\"line\":1,\"character\":35}}}}]}}]}}"
      ;;
    *'"method":"callHierarchy/outgoingCalls"'*)
      send_msg "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[{{\"to\":{{\"name\":\"helper_beta\",\"kind\":12,\"uri\":\"{lib_uri}\",\"range\":{{\"start\":{{\"line\":3,\"character\":0}},\"end\":{{\"line\":3,\"character\":40}}}},\"selectionRange\":{{\"start\":{{\"line\":3,\"character\":7}},\"end\":{{\"line\":3,\"character\":18}}}}}},\"fromRanges\":[{{\"start\":{{\"line\":1,\"character\":4}},\"end\":{{\"line\":1,\"character\":15}}}}]}}]}}"
      ;;
  esac
done
"#,
    );
    fs::write(&server_script, script).unwrap();
    fs::set_permissions(&server_script, fs::Permissions::from_mode(0o755)).unwrap();

    let mutex = FileEditMutex::new();
    let srv = server_script.to_str().unwrap();

    // A. Confinement attack MUST be refused BEFORE touching any file (not even src/lib.rs!)
    let (esc_out, esc_err, esc_touched) = tool_code_symbols_with_server_command(
        &ws,
        &mutex,
        &json!({"action": "rename", "path": "src/lib.rs", "line": 1, "column": 8, "new_name": "escape_attack"}),
        srv,
        &[],
    );
    assert!(esc_err, "confinement escape must fail: {esc_out}");
    assert!(esc_touched.is_empty());
    assert!(
        fs::read_to_string(&lib_rs)
            .unwrap()
            .contains("pub fn compute_alpha"),
        "in-workspace file must remain untouched when WorkspaceEdit escapes confinement"
    );
    assert!(!Path::new("/tmp/tofu_lsp_escape_forbidden.rs").exists());

    // B. Dry-run rename must preview without modifying disk
    let (dry_out, dry_err, dry_touched) = tool_code_symbols_with_server_command(
        &ws,
        &mutex,
        &json!({"action": "rename", "path": "src/lib.rs", "line": 1, "column": 8, "new_name": "compute_omega", "apply": false}),
        srv,
        &[],
    );
    assert!(!dry_err, "{dry_out}");
    assert!(dry_out.contains("[dry-run]"), "{dry_out}");
    assert!(dry_touched.is_empty());
    assert!(fs::read_to_string(&lib_rs)
        .unwrap()
        .contains("compute_alpha"));

    // C. Full atomic multi-file rename (TextDocumentEdit x2 + CreateFile + RenameFile + DeleteFile)
    let (ren_out, ren_err, ren_touched) = tool_code_symbols_with_server_command(
        &ws,
        &mutex,
        &json!({"action": "rename", "path": "src/lib.rs", "line": 1, "column": 8, "new_name": "compute_omega"}),
        srv,
        &[],
    );
    assert!(!ren_err, "{ren_out}");
    assert!(ren_touched.len() >= 4, "touched={ren_touched:?}");
    assert!(fs::read_to_string(&lib_rs)
        .unwrap()
        .contains("pub fn compute_omega"));
    assert_eq!(
        fs::read_to_string(&use_rs).unwrap(),
        "use crate::compute_omega;\npub fn run() -> i32 { compute_omega(41) }\n"
    );
    assert_eq!(
        fs::read_to_string(ws.join("src/generated_note.rs")).unwrap(),
        "// created by rename\n"
    );
    assert!(!old_mod_rs.exists() && ws.join("src/new_mod.rs").exists());
    assert!(!obsolete_rs.exists());

    // D. code_action list -> resolve -> apply
    let (list_out, list_err, _) = tool_code_symbols_with_server_command(
        &ws,
        &mutex,
        &json!({"action": "code_action", "path": "src/lib.rs", "line": 1, "column": 1}),
        srv,
        &[],
    );
    assert!(!list_err, "{list_out}");
    assert!(list_out.contains("Convert return to inline"), "{list_out}");
    assert!(list_out.contains("Add doc comment"), "{list_out}");

    let (act_out, act_err, act_touched) = tool_code_symbols_with_server_command(
        &ws,
        &mutex,
        &json!({"action": "code_action", "path": "src/lib.rs", "line": 1, "column": 1, "action_title": "Convert return to inline", "apply": true}),
        srv,
        &[],
    );
    assert!(!act_err, "{act_out}");
    assert_eq!(act_touched.len(), 1);
    assert!(fs::read_to_string(&lib_rs)
        .unwrap()
        .starts_with("// resolved refactor\n"));

    // E. call_hierarchy_incoming & call_hierarchy_outgoing via live JSON-RPC
    let (inc_out, inc_err, _) = tool_code_symbols_with_server_command(
        &ws,
        &mutex,
        &json!({"action": "call_hierarchy_incoming", "path": "src/lib.rs", "line": 2, "column": 8}),
        srv,
        &[],
    );
    assert!(!inc_err, "{inc_out}");
    assert!(inc_out.contains("src/caller.rs:2:8 run"), "{inc_out}");

    let (out_out, out_err, _) = tool_code_symbols_with_server_command(
        &ws,
        &mutex,
        &json!({"action": "call_hierarchy_outgoing", "path": "src/lib.rs", "line": 2, "column": 8}),
        srv,
        &[],
    );
    assert!(!out_err, "{out_out}");
    assert!(out_out.contains("src/lib.rs:4:8 helper_beta"), "{out_out}");

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn pure_rust_ast_fallback_handles_local_scoped_rename_and_cross_file_call_hierarchy() {
    let ws = temp_dir("tofu-r2f-ast-fallback");
    fs::create_dir_all(ws.join("src")).unwrap();
    // Use `.ts` or `.py` (no LSP installed in CI/container, or fallback on `.kt` / `.swift`)
    // Actually use `.kt` so even if rust-analyzer/pyright/tsserver is installed on host PATH, pure-Rust AST fallback ALWAYS runs deterministically!
    fs::write(
        ws.join("src/math.kt"),
        "fun computeDelta(value: Int): Int {\n    val acc = value + 1\n    return acc * 2\n}\n\nfun unrelated(value: Int): Int {\n    val acc = value + 9\n    return acc\n}\n",
    )
    .unwrap();
    fs::write(
        ws.join("src/app.kt"),
        "fun runPipeline(x: Int): Int {\n    return computeDelta(x)\n}\n",
    )
    .unwrap();

    // 1. Function-local variable rename (`acc` inside `computeDelta`) MUST NOT touch `acc` inside `unrelated`!
    let (ren_out, ren_err) = tool_code_symbols(
        &ws,
        &json!({"action": "rename", "path": "src/math.kt", "line": 2, "column": 9, "new_name": "total"}),
    );
    assert!(!ren_err, "{ren_out}");
    let math_after = fs::read_to_string(ws.join("src/math.kt")).unwrap();
    assert!(math_after.contains("val total = value + 1"), "{math_after}");
    assert!(math_after.contains("return total * 2"), "{math_after}");
    assert!(
        math_after.contains("val acc = value + 9"),
        "local rename leaked into sibling function: {math_after}"
    );

    // 2. Cross-file AST incoming & outgoing call hierarchy
    let (inc, inc_err) = tool_code_symbols(
        &ws,
        &json!({"action": "call_hierarchy_incoming", "path": "src/math.kt", "line": 1, "column": 5}),
    );
    assert!(!inc_err, "{inc}");
    assert!(
        inc.contains("src/app.kt") && inc.contains("runPipeline"),
        "expected cross-file caller runPipeline: {inc}"
    );

    let (outg, outg_err) = tool_code_symbols(
        &ws,
        &json!({"action": "call_hierarchy_outgoing", "path": "src/app.kt", "line": 1, "column": 5}),
    );
    assert!(!outg_err, "{outg}");
    assert!(
        outg.contains("src/math.kt") && outg.contains("computeDelta"),
        "expected cross-file callee computeDelta: {outg}"
    );

    let _ = fs::remove_dir_all(&ws);
}

// ── 3. Shadow-Git Checkpoint / Diff / Rewind + ProductionToolPort + Surface ─

#[test]
fn shadow_git_handles_binary_exec_bits_selective_rewind_and_production_port_read_invalidation() {
    let ws = temp_dir("tofu-r2f-rewind-e2e");
    let data_root = temp_dir("tofu-r2f-rewind-store");
    let mutex = FileEditMutex::new();

    // Initialize real Git repo with branch, .gitignore, staged file, binary file, executable script
    let git = |args: &[&str]| -> String {
        let out = Command::new("git")
            .current_dir(&ws)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    git(&["init", "-b", "feature/demo"]);
    fs::write(ws.join(".gitignore"), "ignored_out/\n").unwrap();
    fs::create_dir_all(ws.join("bin")).unwrap();
    fs::create_dir_all(ws.join("ignored_out")).unwrap();
    fs::write(ws.join("bin/run.sh"), "#!/bin/sh\necho v1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(ws.join("bin/run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let bin_blob: Vec<u8> = vec![0x89, 0x50, 0x4E, 0x47, 0x00, 0x01, 0x02, 0xFF];
    fs::write(ws.join("asset.bin"), &bin_blob).unwrap();
    fs::write(ws.join("notes.txt"), "original notes\n").unwrap();
    fs::write(ws.join("ignored_out/cache.dat"), "keep-cache\n").unwrap();
    git(&["add", ".gitignore", "notes.txt"]);
    git(&["commit", "-m", "init"]);

    let head_before = fs::read(ws.join(".git/HEAD")).unwrap();
    let index_before = fs::read(ws.join(".git/index")).unwrap();
    let status_before = git(&["status", "--porcelain"]);
    let log_before = git(&["log", "--oneline"]);

    // Wire full ProductionToolPort with isolated data_root
    let port = ProductionToolPort::new(ws.clone(), 1, "turn-r2f", None, None)
        .with_data_root(data_root.clone());
    assert_eq!(port.effect_class("workspace_diff"), EffectClass::ReadOnly);
    assert_eq!(
        port.effect_class("workspace_checkpoint"),
        EffectClass::Mutating
    );
    assert_eq!(port.effect_class("workspace_rewind"), EffectClass::Mutating);

    let cancel = CancelToken::new();
    let invoke = |name: &str, args: Value| -> (String, bool) {
        let call = ToolCall {
            id: format!("call-{name}"),
            name: name.to_owned(),
            arguments: args.to_string(),
        };
        match port.run(&call, &cancel) {
            ToolRun::Finished { output, is_error } => (output, is_error),
            other => panic!("unexpected ToolRun for {name}: {other:?}"),
        }
    };

    // 1. Create checkpoint #1
    let (cp1_out, cp1_err) = invoke(
        "workspace_checkpoint",
        json!({"action": "create", "label": "baseline"}),
    );
    assert!(!cp1_err, "{cp1_out}");
    let cp1_id = serde_json::from_str::<Value>(&cp1_out).unwrap()["checkpoint"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 2. Read notes.txt via read_file (seeds ReadFileTracker!) then mutate everything
    let (r1, r1_err) = invoke("read_file", json!({"path": "notes.txt"}));
    assert!(!r1_err && r1.contains("original notes"), "{r1}");

    fs::write(ws.join("notes.txt"), "mutated notes\n").unwrap();
    fs::write(ws.join("bin/run.sh"), "#!/bin/sh\necho broken\n").unwrap();
    fs::remove_file(ws.join("asset.bin")).unwrap();
    fs::create_dir_all(ws.join("nested/sub")).unwrap();
    fs::write(ws.join("nested/sub/extra.txt"), "created after cp1\n").unwrap();

    // Read mutated notes.txt (seeds ReadFileTracker with mutated sha!)
    let (r2, r2_err) = invoke("read_file", json!({"path": "notes.txt"}));
    assert!(!r2_err && r2.contains("mutated notes"), "{r2}");

    // 3. Create checkpoint #2 & diff cp1 -> cp2
    let (cp2_out, cp2_err) = invoke(
        "workspace_checkpoint",
        json!({"action": "create", "label": "after-edits"}),
    );
    assert!(!cp2_err, "{cp2_out}");
    let cp2_id = serde_json::from_str::<Value>(&cp2_out).unwrap()["checkpoint"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let (list_out, list_err) = invoke("workspace_checkpoint", json!({"action": "list"}));
    assert!(!list_err, "{list_out}");
    assert_eq!(
        serde_json::from_str::<Value>(&list_out).unwrap()["count"],
        2
    );

    let (diff_out, diff_err) = invoke(
        "workspace_diff",
        json!({"from": cp1_id, "to": cp2_id, "paths": ["notes.txt"]}),
    );
    assert!(!diff_err, "{diff_out}");
    assert!(
        diff_out.contains("notes.txt") && !diff_out.contains("run.sh"),
        "{diff_out}"
    );

    // 4. Selective rewind of ONLY `notes.txt`
    let (sel_out, sel_err) = invoke(
        "workspace_rewind",
        json!({"checkpoint_id": cp1_id, "paths": ["notes.txt"]}),
    );
    assert!(!sel_err, "{sel_out}");
    assert_eq!(
        fs::read_to_string(ws.join("notes.txt")).unwrap(),
        "original notes\n"
    );
    assert_eq!(
        fs::read_to_string(ws.join("bin/run.sh")).unwrap(),
        "#!/bin/sh\necho broken\n",
        "selective rewind must not touch unselected files"
    );

    // Verify ReadFileTracker was invalidated after rewind (returns real content, not stale dedup!)
    let (r3, r3_err) = invoke("read_file", json!({"path": "notes.txt"}));
    assert!(!r3_err, "{r3}");
    assert!(
        r3.contains("original notes") && !r3.contains("[unchanged:"),
        "read_file after rewind must return fresh restored content: {r3}"
    );

    // 5. Full rewind back to cp1: restores binary asset, executable bit 0o755, removes extra file & empty dirs
    let (rw_out, rw_err) = invoke("workspace_rewind", json!({"checkpoint_id": cp1_id}));
    assert!(!rw_err, "{rw_out}");
    assert_eq!(fs::read(ws.join("asset.bin")).unwrap(), bin_blob);
    assert_eq!(
        fs::read_to_string(ws.join("bin/run.sh")).unwrap(),
        "#!/bin/sh\necho v1\n"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(ws.join("bin/run.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755, "executable mode must be restored");
    }
    assert!(!ws.join("nested/sub/extra.txt").exists());
    assert!(
        !ws.join("nested").exists(),
        "empty parent dirs should be pruned"
    );
    assert_eq!(
        fs::read_to_string(ws.join("ignored_out/cache.dat")).unwrap(),
        "keep-cache\n",
        ".gitignore'd files must survive rewind untouched"
    );

    // 6. Real Git repo state MUST be 100% untouched!
    assert_eq!(fs::read(ws.join(".git/HEAD")).unwrap(), head_before);
    assert_eq!(fs::read(ws.join(".git/index")).unwrap(), index_before);
    assert_eq!(git(&["status", "--porcelain"]), status_before);
    assert_eq!(git(&["log", "--oneline"]), log_before);

    // 7. Standalone empty non-git directory checkpoint + file<->dir transition rewind
    let empty_ws = temp_dir("tofu-r2f-empty-nongit");
    let empty_store = temp_dir("tofu-r2f-empty-store");
    let (e_cp, e_err) = tool_workspace_checkpoint(
        &empty_ws,
        Some(&empty_store),
        None,
        &json!({"label": "empty"}),
    );
    assert!(!e_err, "{e_cp}");
    fs::create_dir_all(empty_ws.join("foo")).unwrap();
    fs::write(empty_ws.join("foo/bar.txt"), "hello").unwrap();
    let (d_out, d_err) = tool_workspace_diff(&empty_ws, Some(&empty_store), &json!({}));
    assert!(!d_err && d_out.contains("foo/bar.txt"), "{d_out}");
    let (r_out, r_err) = tool_workspace_rewind(
        &empty_ws,
        Some(&empty_store),
        &mutex,
        &json!({"checkpoint_id": "latest"}),
    );
    assert!(!r_err, "{r_out}");
    assert!(!empty_ws.join("foo/bar.txt").exists());

    // 8. Deferred tool surface verification: zero Round-0 wire growth!
    let cfg = Map::new();
    let mut worker_eager = Vec::new();
    let opts = ToolSurfaceOptions {
        role: SessionRole::TaskWorkerL2,
        config: &cfg,
        ledger_active: true,
        can_write_worker: true,
        has_git_workspace: true,
        conversation_input_allowed: false,
        has_project_workspace: true,
        mcp_tools: &[],
    };
    advertise_role_tools(&mut worker_eager, &opts);
    let worker_deferred = deferred_role_tool_specs(&opts);
    let proj = reconcile_turn_tool_surface_with_deferred(
        worker_eager,
        &worker_deferred,
        &cfg,
        1,
        "conv-r2f-surface",
        0,
        None,
        &[],
    );
    for deferred_tool in [
        "workspace_checkpoint",
        "workspace_diff",
        "workspace_rewind",
        "repo_map",
        "code_symbols",
    ] {
        assert!(
            !proj.wire_visible_names.contains(deferred_tool),
            "{deferred_tool} must stay deferred off Round-0 wire"
        );
        assert!(
            proj.executable_catalog
                .iter()
                .any(|s| s["function"]["name"] == deferred_tool),
            "{deferred_tool} must be in executable_catalog for search_tools + execute"
        );
    }

    let _ = fs::remove_dir_all(&ws);
    let _ = fs::remove_dir_all(&data_root);
    let _ = fs::remove_dir_all(&empty_ws);
    let _ = fs::remove_dir_all(&empty_store);
}

// ── 4. Wave 7 Track C: LSP 3.17 Pull, $/progress, Cross-File Delta, Retention & Hybrid Search ──

#[cfg(unix)]
#[test]
fn w7_lsp317_pull_diagnostics_progress_readiness_and_timed_out_distinction() {
    use std::os::unix::fs::PermissionsExt;

    let ws = temp_dir("tofu-w7-lsp317-pull");
    fs::create_dir_all(ws.join("src")).unwrap();
    let lib_rs = ws.join("src/lib.rs");
    fs::write(&lib_rs, "pub fn add(a: i32, b: i32) -> i32 { a + b }\n").unwrap();

    // Marker file controls whether mock LSP is still indexing (`$/progress` active) or ready.
    let ready_marker = ws.join(".indexing_done");
    let end_sent_marker = ws.join(".progress_end_sent");
    let server_script = ws.join("mock_lsp317_pull.sh");
    let script = format!(
        r#"#!/bin/sh
READY="{ready}"
END_SENT="{end_sent}"
PROGRESS_ENDED=0
send_msg() {{
  body="$1"
  len=$(printf '%s' "$body" | wc -c | tr -d ' ')
  printf 'Content-Length: %s\r\n\r\n%s' "$len" "$body"
}}
read_msg() {{
  cl=""
  while IFS= read -r line; do
    line=$(printf '%s' "$line" | tr -d '\r')
    if [ -z "$line" ]; then
      break
    fi
    case "$line" in
      Content-Length:*|content-length:*)
        cl=$(printf '%s' "${{line#*:}}" | tr -d ' ')
        ;;
    esac
  done
  if [ -z "$cl" ]; then
    return 1
  fi
  head -c "$cl"
}}
extract_id() {{
  printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'
}}
while body=$(read_msg); do
  id=$(extract_id "$body")
  case "$body" in
    *'"method":"initialize"'*)
      # Advertise LSP 3.17 pull diagnostics AND start active $/progress workDone token
      # BEFORE initialize reply so client knows indexing is in flight immediately.
      send_msg '{{"jsonrpc":"2.0","method":"$/progress","params":{{"token":"cargo-index","value":{{"kind":"begin","title":"Indexing workspace"}}}}}}'
      send_msg "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"capabilities\":{{\"diagnosticProvider\":{{\"identifier\":\"mock-rustc\",\"interFileDependencies\":true,\"workspaceDiagnostics\":false}}}}}}}}"
      ;;
    *'"method":"textDocument/didSave"'*)
      if [ "$PROGRESS_ENDED" = "0" ] && [ -f "$READY" ]; then
        send_msg '{{"jsonrpc":"2.0","method":"$/progress","params":{{"token":"cargo-index","value":{{"kind":"end"}}}}}}'
        PROGRESS_ENDED=1
        printf 'done' > "$END_SENT"
      fi
      ;;
    *'"method":"textDocument/diagnostic"'*)
      if grep -q "BROKEN_TYPE" "{lib_path}"; then
        send_msg "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"kind\":\"full\",\"resultId\":\"r-err\",\"items\":[{{\"range\":{{\"start\":{{\"line\":0,\"character\":36}},\"end\":{{\"line\":0,\"character\":47}}}},\"severity\":1,\"message\":\"mismatched types: expected i32, found &str\"}}]}}}}"
      else
        send_msg "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"kind\":\"full\",\"resultId\":\"r-ok\",\"items\":[]}}}}"
      fi
      ;;
  esac
done
"#,
        ready = ready_marker.display(),
        end_sent = end_sent_marker.display(),
        lib_path = lib_rs.display(),
    );
    fs::write(&server_script, script).unwrap();
    fs::set_permissions(&server_script, fs::Permissions::from_mode(0o755)).unwrap();

    register_warm_session_with_command(&ws, &lib_rs, server_script.to_str().unwrap(), &[])
        .expect("register pull mock LSP");

    // 1. While `$/progress` is active, status MUST be `Indexing` (NEVER `WarmClean`!).
    let st_indexing = post_edit_lsp_status(&ws, &lib_rs);
    assert_eq!(
        st_indexing,
        PostEditLspStatus::Indexing,
        "indexing LSP must NEVER masquerade as WarmClean"
    );

    // Even while indexing, syntax errors in `post_edit_instant_diagnostics` are still caught
    // via instant in-process AST / cold compiler fallback!
    fs::write(&lib_rs, "pub fn add(a: i32) -> i32 { let = 5; }\n").unwrap();
    let fallback_diag = post_edit_instant_diagnostics(&ws, &lib_rs)
        .expect("while LSP is indexing, cold rustfmt/AST check must still catch syntax errors");
    assert!(
        fallback_diag.contains("error") || fallback_diag.contains("expected"),
        "{fallback_diag}"
    );

    // 2. Finish indexing (`$/progress` end), write semantic error (valid syntax, bad type),
    // and verify LSP 3.17 `textDocument/diagnostic` pull returns exact error WITHOUT sleeping!
    fs::write(&ready_marker, "ready").unwrap();
    fs::write(&lib_rs, "pub fn add(a: i32) -> i32 { BROKEN_TYPE }\n").unwrap();
    // Deliver one `didSave` so mock server emits `$/progress` end, then wait for the
    // mock script's pipe frame to be ingested before timing deterministic pull.
    let _ = post_edit_lsp_status(&ws, &lib_rs);
    let wait_deadline = Instant::now() + std::time::Duration::from_secs(2);
    while !end_sent_marker.is_file() && Instant::now() < wait_deadline {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(
        end_sent_marker.is_file(),
        "mock server did not send $/progress end"
    );
    // Allow reader thread to process the already-flushed $/progress end frame.
    let mut st_err = PostEditLspStatus::Indexing;
    let mut pull_elapsed = std::time::Duration::ZERO;
    while Instant::now() < wait_deadline {
        let t_pull = Instant::now();
        st_err = post_edit_lsp_status(&ws, &lib_rs);
        pull_elapsed = t_pull.elapsed();
        if st_err != PostEditLspStatus::Indexing {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    match st_err {
        PostEditLspStatus::WarmDiagnostics(msg) => {
            assert!(
                msg.contains("mismatched types: expected i32, found &str"),
                "expected exact pull diagnostic, got: {msg}"
            );
        }
        other => panic!("expected WarmDiagnostics from LSP 3.17 pull, got {other:?}"),
    }
    assert!(
        pull_elapsed.as_millis() < 350,
        "deterministic LSP 3.17 pull must NOT hit legacy 450ms sleep (elapsed={}ms)",
        pull_elapsed.as_millis()
    );

    // 3. Fix the semantic error -> deterministic pull confirms `WarmClean`!
    fs::write(&lib_rs, "pub fn add(a: i32, b: i32) -> i32 { a + b }\n").unwrap();
    let t_clean = Instant::now();
    let st_clean = post_edit_lsp_status(&ws, &lib_rs);
    assert_eq!(st_clean, PostEditLspStatus::WarmClean);
    assert!(
        t_clean.elapsed().as_millis() < 350,
        "clean LSP 3.17 pull must return immediately without sleeping"
    );

    // 4. Silent push-only server (no `diagnosticProvider`, never sends `publishDiagnostics`)
    // MUST return `TimedOut`, NEVER `WarmClean`!
    let ws_silent = temp_dir("tofu-w7-lsp-silent");
    fs::create_dir_all(ws_silent.join("src")).unwrap();
    let silent_rs = ws_silent.join("src/silent.rs");
    fs::write(&silent_rs, "pub fn ok() {}\n").unwrap();
    let silent_script = ws_silent.join("mock_silent_lsp.sh");
    fs::write(
        &silent_script,
        r#"#!/bin/sh
send_msg() {
  body="$1"
  len=$(printf '%s' "$body" | wc -c | tr -d ' ')
  printf 'Content-Length: %s\r\n\r\n%s' "$len" "$body"
}
read_msg() {
  cl=""
  while IFS= read -r line; do
    line=$(printf '%s' "$line" | tr -d '\r')
    if [ -z "$line" ]; then break; fi
    case "$line" in
      Content-Length:*|content-length:*) cl=$(printf '%s' "${line#*:}" | tr -d ' ') ;;
    esac
  done
  if [ -z "$cl" ]; then return 1; fi
  head -c "$cl"
}
extract_id() { printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }
while body=$(read_msg); do
  id=$(extract_id "$body")
  case "$body" in
    *'"method":"initialize"'*)
      send_msg "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{}}}"
      ;;
  esac
done
"#,
    )
    .unwrap();
    fs::set_permissions(&silent_script, fs::Permissions::from_mode(0o755)).unwrap();
    register_warm_session_with_command(
        &ws_silent,
        &silent_rs,
        silent_script.to_str().unwrap(),
        &[],
    )
    .expect("register silent push-only mock LSP");
    let st_timeout = post_edit_lsp_status(&ws_silent, &silent_rs);
    assert_eq!(
        st_timeout,
        PostEditLspStatus::TimedOut,
        "silent push-only server must return TimedOut, NEVER WarmClean"
    );

    let _ = fs::remove_dir_all(&ws);
    let _ = fs::remove_dir_all(&ws_silent);
    let _ = prune_lsp_sessions(None);
}

#[cfg(unix)]
#[test]
fn w7_cross_file_diagnostics_delta_surfaces_broken_caller_in_edit_file_result() {
    use std::os::unix::fs::PermissionsExt;

    // Part A: LSP 3.17 pull (`relatedDocuments` + `workspace/diagnostic`) wired through full
    // `ProductionToolPort` `read_file` -> `edit_file`!
    let ws = temp_dir("tofu-w7-crossfile-pull");
    fs::create_dir_all(ws.join("src")).unwrap();
    let file_a = ws.join("src/api.rs");
    let file_b = ws.join("src/caller.rs");
    let file_c = ws.join("src/preexisting.rs");
    fs::write(&file_a, "pub fn compute(x: i32) -> i32 { x + 1 }\n").unwrap();
    fs::write(&file_b, "pub fn run() -> i32 { crate::api::compute(1) }\n").unwrap();
    fs::write(&file_c, "pub fn legacy() { let unused = 1; }\n").unwrap();

    let canon_a = fs::canonicalize(&file_a).unwrap();
    let canon_b = fs::canonicalize(&file_b).unwrap();
    let canon_c = fs::canonicalize(&file_c).unwrap();
    let uri_b = format!("file://{}", canon_b.display());
    let uri_c = format!("file://{}", canon_c.display());

    let pull_script = ws.join("mock_crossfile_pull.sh");
    let script_a = format!(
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
    if [ -z "$line" ]; then break; fi
    case "$line" in
      Content-Length:*|content-length:*) cl=$(printf '%s' "${{line#*:}}" | tr -d ' ') ;;
    esac
  done
  if [ -z "$cl" ]; then return 1; fi
  head -c "$cl"
}}
extract_id() {{ printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }}
while body=$(read_msg); do
  id=$(extract_id "$body")
  case "$body" in
    *'"method":"initialize"'*)
      # Pre-seed File C with a pre-existing warning BEFORE any edit happens.
      send_msg "{{\"jsonrpc\":\"2.0\",\"method\":\"textDocument/publishDiagnostics\",\"params\":{{\"uri\":\"{uri_c}\",\"diagnostics\":[{{\"range\":{{\"start\":{{\"line\":0,\"character\":22}},\"end\":{{\"line\":0,\"character\":28}}}},\"severity\":2,\"message\":\"unused variable: pre_existing_noise\"}}]}}}}"
      send_msg "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"capabilities\":{{\"diagnosticProvider\":{{\"interFileDependencies\":true,\"workspaceDiagnostics\":true}}}}}}}}"
      ;;
    *'"method":"textDocument/diagnostic"'*)
      if grep -q "y: i32" "{file_a_path}"; then
        # File A itself is valid, but File B broke because compute() now takes 2 args!
        send_msg "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"kind\":\"full\",\"items\":[],\"relatedDocuments\":{{\"{uri_b}\":{{\"kind\":\"full\",\"items\":[{{\"range\":{{\"start\":{{\"line\":0,\"character\":22}},\"end\":{{\"line\":0,\"character\":43}}}},\"severity\":1,\"message\":\"this function takes 2 arguments but 1 argument was supplied\"}}]}}}}}}}}"
      else
        send_msg "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"kind\":\"full\",\"items\":[]}}}}"
      fi
      ;;
    *'"method":"workspace/diagnostic"'*)
      # Re-emit File C's unchanged pre-existing warning; delta filter must suppress it!
      send_msg "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"items\":[{{\"uri\":\"{uri_c}\",\"kind\":\"full\",\"items\":[{{\"range\":{{\"start\":{{\"line\":0,\"character\":22}},\"end\":{{\"line\":0,\"character\":28}}}},\"severity\":2,\"message\":\"unused variable: pre_existing_noise\"}}]}}]}}}}"
      ;;
  esac
done
"#,
        uri_b = uri_b,
        uri_c = uri_c,
        file_a_path = canon_a.display(),
    );
    fs::write(&pull_script, script_a).unwrap();
    fs::set_permissions(&pull_script, fs::Permissions::from_mode(0o755)).unwrap();

    register_warm_session_with_command(&ws, &file_a, pull_script.to_str().unwrap(), &[])
        .expect("register cross-file pull mock LSP");

    let port = ProductionToolPort::new(ws.clone(), 1, "turn-w7-crossfile", None, None);
    let cancel = CancelToken::new();
    let invoke = |name: &str, args: Value| -> (String, bool) {
        let call = ToolCall {
            id: format!("call-w7-{name}"),
            name: name.to_owned(),
            arguments: args.to_string(),
        };
        match port.run(&call, &cancel) {
            ToolRun::Finished { output, is_error } => (output, is_error),
            other => panic!("unexpected ToolRun: {other:?}"),
        }
    };

    let (read_out, read_err) = invoke("read_file", json!({"path": "src/api.rs"}));
    assert!(!read_err, "{read_out}");

    // Edit File A's function signature (File A remains valid Rust; File B breaks!)
    let (edit_out, edit_err) = invoke(
        "edit_file",
        json!({
            "path": "src/api.rs",
            "old_text": "pub fn compute(x: i32) -> i32 { x + 1 }",
            "new_text": "pub fn compute(x: i32, y: i32) -> i32 { x + y }"
        }),
    );
    assert!(!edit_err, "{edit_out}");
    assert!(
        edit_out.contains("[LSP Cross-File Diagnostics"),
        "edit_file must immediately surface cross-file diagnostics header:\n{edit_out}"
    );
    assert!(
        edit_out.contains("src/caller.rs:1:23: [error] this function takes 2 arguments but 1 argument was supplied"),
        "edit_file must include broken File B caller error:\n{edit_out}"
    );
    assert!(
        !edit_out.contains("pre_existing_noise"),
        "unchanged pre-existing File C warning must NOT be falsely reported in delta:\n{edit_out}"
    );

    // Part B: Push-only LSP publishing File B error into `guard.diagnostics` before File A clean push.
    let ws_push = temp_dir("tofu-w7-crossfile-push");
    fs::create_dir_all(ws_push.join("src")).unwrap();
    let pa = ws_push.join("src/a.rs");
    let pb = ws_push.join("src/b.rs");
    fs::write(&pa, "pub struct Config { pub port: u16 }\n").unwrap();
    fs::write(&pb, "pub fn p(c: Config) -> u16 { c.port }\n").unwrap();
    let uri_pa = format!("file://{}", fs::canonicalize(&pa).unwrap().display());
    let uri_pb = format!("file://{}", fs::canonicalize(&pb).unwrap().display());

    let push_script = ws_push.join("mock_crossfile_push.sh");
    fs::write(
        &push_script,
        format!(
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
    if [ -z "$line" ]; then break; fi
    case "$line" in
      Content-Length:*|content-length:*) cl=$(printf '%s' "${{line#*:}}" | tr -d ' ') ;;
    esac
  done
  if [ -z "$cl" ]; then return 1; fi
  head -c "$cl"
}}
extract_id() {{ printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }}
while body=$(read_msg); do
  id=$(extract_id "$body")
  case "$body" in
    *'"method":"initialize"'*)
      send_msg "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"capabilities\":{{}}}}}}"
      ;;
    *'"method":"textDocument/didSave"'*)
      send_msg "{{\"jsonrpc\":\"2.0\",\"method\":\"textDocument/publishDiagnostics\",\"params\":{{\"uri\":\"{uri_pb}\",\"diagnostics\":[{{\"range\":{{\"start\":{{\"line\":0,\"character\":31}},\"end\":{{\"line\":0,\"character\":35}}}},\"severity\":1,\"message\":\"no field 'port' on type 'Config'\"}}]}}}}"
      send_msg "{{\"jsonrpc\":\"2.0\",\"method\":\"textDocument/publishDiagnostics\",\"params\":{{\"uri\":\"{uri_pa}\",\"diagnostics\":[]}}}}"
      ;;
  esac
done
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&push_script, fs::Permissions::from_mode(0o755)).unwrap();
    register_warm_session_with_command(&ws_push, &pa, push_script.to_str().unwrap(), &[])
        .expect("register push-only cross-file mock LSP");

    fs::write(&pa, "pub struct Config { pub bind_port: u16 }\n").unwrap();
    let push_diag = post_edit_instant_diagnostics(&ws_push, &pa)
        .expect("push-only cross-file delta must surface File B error");
    assert!(
        push_diag.contains("src/b.rs:1:32: [error] no field 'port' on type 'Config'"),
        "{push_diag}"
    );

    let _ = fs::remove_dir_all(&ws);
    let _ = fs::remove_dir_all(&ws_push);
    let _ = prune_lsp_sessions(None);
}

#[cfg(unix)]
#[test]
fn w7_lsp_discovery_cold_checks_and_deleted_worktree_retention_cleanup() {
    use std::os::unix::fs::PermissionsExt;

    let ws = temp_dir("tofu-w7-discovery-cold");
    let make_exec = |p: &Path| {
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
    };

    // 1. Repo-local discovery: `node_modules/.bin/typescript-language-server`, `.venv/bin/basedpyright-langserver`,
    // plus `tofu.toolchains.json` bin paths (`zls`, `jdtls`).
    let ts_bin = ws.join("node_modules/.bin/typescript-language-server");
    let py_bin = ws.join(".venv/bin/basedpyright-langserver");
    let tc_root = ws.join("custom_toolchains");
    let zls_bin = tc_root.join("bin/zls");
    let jdtls_bin = tc_root.join("bin/jdtls");
    make_exec(&ts_bin);
    make_exec(&py_bin);
    make_exec(&zls_bin);
    make_exec(&jdtls_bin);
    fs::write(
        ws.join("tofu.toolchains.json"),
        json!({
            "version": 1,
            "toolchains": {
                "zig-local": {
                    "location": tc_root.to_string_lossy(),
                    "install": "echo installed",
                    "path": ["bin"],
                    "env": {"TOFU_TEST_TC": "1"}
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let (found_ts, ts_args) =
        discover_lsp_server_with_tmp_roots(&ws, &ws.join("app.tsx"), &[]).unwrap();
    assert_eq!(
        fs::canonicalize(&found_ts).unwrap(),
        fs::canonicalize(&ts_bin).unwrap()
    );
    assert_eq!(ts_args, vec!["--stdio"]);

    let (found_py, py_args) =
        discover_lsp_server_with_tmp_roots(&ws, &ws.join("main.py"), &[]).unwrap();
    assert_eq!(
        fs::canonicalize(&found_py).unwrap(),
        fs::canonicalize(&py_bin).unwrap()
    );
    assert_eq!(py_args, vec!["--stdio"]);

    // When `typescript-language-server` is removed, repo-local `vtsls` is discovered next.
    fs::remove_file(&ts_bin).unwrap();
    let vtsls_bin = ws.join("node_modules/.bin/vtsls");
    make_exec(&vtsls_bin);
    let (found_vtsls, vtsls_args) =
        discover_lsp_server_with_tmp_roots(&ws, &ws.join("app.ts"), &[]).unwrap();
    assert_eq!(
        fs::canonicalize(&found_vtsls).unwrap(),
        fs::canonicalize(&vtsls_bin).unwrap()
    );
    assert_eq!(vtsls_args, vec!["--stdio"]);

    // When `basedpyright-langserver` is removed, repo-local `ruff` -> `ruff server` is discovered.
    fs::remove_file(&py_bin).unwrap();
    let ruff_bin = ws.join(".venv/bin/ruff");
    make_exec(&ruff_bin);
    let (found_ruff, ruff_args) =
        discover_lsp_server_with_tmp_roots(&ws, &ws.join("main.py"), &[]).unwrap();
    assert_eq!(
        fs::canonicalize(&found_ruff).unwrap(),
        fs::canonicalize(&ruff_bin).unwrap()
    );
    assert_eq!(ruff_args, vec!["server"]);

    // `tofu.toolchains.json` resolves `zls` and `jdtls`.
    let (found_zls, _) =
        discover_lsp_server_with_tmp_roots(&ws, &ws.join("build.zig"), &[]).unwrap();
    assert_eq!(
        fs::canonicalize(&found_zls).unwrap(),
        fs::canonicalize(&zls_bin).unwrap()
    );
    let (found_jdtls, _) =
        discover_lsp_server_with_tmp_roots(&ws, &ws.join("Main.java"), &[]).unwrap();
    assert_eq!(
        fs::canonicalize(&found_jdtls).unwrap(),
        fs::canonicalize(&jdtls_bin).unwrap()
    );

    // 2. Pure-Rust TOML / YAML / JSON + CcdbCache C/C++ + cold Rust syntax diagnostics.
    let bad_toml = ws.join("Cargo.toml");
    fs::write(&bad_toml, "[package]\nname = \"demo\"\nname = \"dup\"\n").unwrap();
    let toml_diag = post_edit_instant_diagnostics(&ws, &bad_toml).expect("invalid TOML caught");
    assert!(toml_diag.contains("TOML CHECK"), "{toml_diag}");
    fs::write(
        &bad_toml,
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    assert!(post_edit_instant_diagnostics(&ws, &bad_toml).is_none());

    let bad_yaml = ws.join("config.yaml");
    fs::write(&bad_yaml, "service:\n\tport: 8080\n").unwrap();
    let yaml_diag = post_edit_instant_diagnostics(&ws, &bad_yaml).expect("invalid YAML caught");
    assert!(yaml_diag.contains("YAML CHECK"), "{yaml_diag}");
    fs::write(&bad_yaml, "service:\n  port: 8080\n").unwrap();
    assert!(post_edit_instant_diagnostics(&ws, &bad_yaml).is_none());

    // C/C++ with `compile_commands.json` (`CcdbCache` + `gcc`/`clang -fsyntax-only`)
    let inc_dir = ws.join("custom_inc");
    fs::create_dir_all(&inc_dir).unwrap();
    fs::write(inc_dir.join("defs.h"), "typedef int my_val_t;\n").unwrap();
    let c_file = ws.join("src/widget.c");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(
        &c_file,
        "#include \"defs.h\"\nmy_val_t ok(void) { return 42; }\n",
    )
    .unwrap();
    let canon_ws = fs::canonicalize(&ws).unwrap();
    let canon_c = fs::canonicalize(&c_file).unwrap();
    fs::write(
        ws.join("compile_commands.json"),
        json!([{
            "directory": canon_ws.to_string_lossy(),
            "file": canon_c.to_string_lossy(),
            "arguments": ["cc", "-I", inc_dir.to_string_lossy(), "-c", canon_c.to_string_lossy()]
        }])
        .to_string(),
    )
    .unwrap();
    // Valid C file using custom `-I` from `compile_commands.json` -> clean!
    assert!(
        post_edit_instant_diagnostics(&ws, &c_file).is_none(),
        "valid C file with compile_commands.json include path must pass cleanly"
    );
    // Syntax-broken C file -> caught by `CcdbCache` `-fsyntax-only`!
    fs::write(
        &c_file,
        "#include \"defs.h\"\nmy_val_t broken(void) { return 42 }\n",
    )
    .unwrap();
    let c_diag = post_edit_instant_diagnostics(&ws, &c_file).expect("broken C file must be caught");
    assert!(
        c_diag.contains("COMPILE CHECK") || c_diag.contains("expected"),
        "{c_diag}"
    );

    // 3. `ResourceClass::Retention` cleanup: deleting a worktree reaps its LSP child process!
    let wt = temp_dir("tofu-w7-deleted-wt");
    let wt_rs = wt.join("lib.rs");
    fs::write(&wt_rs, "pub fn ping() {}\n").unwrap();
    let pid_file = temp_dir("tofu-w7-pid-store").join("child.pid");
    let wt_script = wt.join("mock_wt_lsp.sh");
    fs::write(
        &wt_script,
        format!(
            r#"#!/bin/sh
echo "$$" > "{pid}"
send_msg() {{
  body="$1"
  len=$(printf '%s' "$body" | wc -c | tr -d ' ')
  printf 'Content-Length: %s\r\n\r\n%s' "$len" "$body"
}}
read_msg() {{
  cl=""
  while IFS= read -r line; do
    line=$(printf '%s' "$line" | tr -d '\r')
    if [ -z "$line" ]; then break; fi
    case "$line" in
      Content-Length:*|content-length:*) cl=$(printf '%s' "${{line#*:}}" | tr -d ' ') ;;
    esac
  done
  if [ -z "$cl" ]; then return 1; fi
  head -c "$cl"
}}
extract_id() {{ printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }}
while body=$(read_msg); do
  id=$(extract_id "$body")
  case "$body" in
    *'"method":"initialize"'*)
      send_msg "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"capabilities\":{{}}}}}}"
      ;;
  esac
done
"#,
            pid = pid_file.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&wt_script, fs::Permissions::from_mode(0o755)).unwrap();

    register_warm_session_with_command(&wt, &wt_rs, wt_script.to_str().unwrap(), &[])
        .expect("register deleted-worktree mock LSP");
    assert!(is_session_warm_or_spawning(&wt, &wt_rs));
    let child_pid: u32 = fs::read_to_string(&pid_file)
        .expect("child pid recorded")
        .trim()
        .parse()
        .expect("valid pid");

    // Delete the worktree directory and trigger retention prune.
    fs::remove_dir_all(&wt).unwrap();
    let evicted = prune_lsp_sessions(None);
    assert!(
        evicted >= 1,
        "deleted worktree LSP session must be evicted by prune_lsp_sessions"
    );
    assert!(!is_session_warm_or_spawning(&wt, &wt_rs));
    // Verify the OS process was terminated and reaped (no orphan child!).
    let alive = Command::new("kill")
        .args(["-0", &child_pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(!alive, "evicted LSP child pid {child_pid} must be reaped");

    let _ = fs::remove_dir_all(&ws);
    if let Some(p) = pid_file.parent() {
        let _ = fs::remove_dir_all(p);
    }
}

#[test]
fn w7_incremental_ast_cache_and_hybrid_symbol_search_top3_under_10ms() {
    let ws = temp_dir("tofu-w7-inc-ast-hybrid");
    fs::create_dir_all(ws.join("src/auth")).unwrap();
    fs::create_dir_all(ws.join("src/billing")).unwrap();
    fs::create_dir_all(ws.join("src/storage")).unwrap();
    fs::create_dir_all(ws.join("src/routing")).unwrap();

    fs::write(
        ws.join("src/auth/jwt_verifier.rs"),
        "/// Validates Ed25519 bearer JWT token signatures and clock skew claims.\npub fn verifyJwtBearerToken(token: &str, clock_skew_secs: u64) -> bool {\n    !token.is_empty() && clock_skew_secs < 300\n}\n",
    )
    .unwrap();
    fs::write(
        ws.join("src/auth/oauth_pkce.ts"),
        "/** Exchanges OAuth PKCE verifier challenge for a refreshed bearer token. */\nexport function exchangePkceAuthorizationCode(verifier: string): string {\n  return verifier;\n}\n",
    )
    .unwrap();
    fs::write(
        ws.join("src/billing/proration.py"),
        "def compute_seat_proration_invoice(seats: int, days_remaining: int) -> int:\n    \"\"\"Compute prorated monthly invoice charge for workspace seats.\"\"\"\n    return seats * days_remaining\n",
    )
    .unwrap();
    fs::write(
        ws.join("src/storage/wal_compactor.rs"),
        "/// Compacts append-only write-ahead log segments and updates checkpoint fences.\npub struct WalSegmentCompactor {}\nimpl WalSegmentCompactor {\n    pub fn compact_wal_segments(&self, epoch: u64) -> u64 { epoch + 1 }\n}\n",
    )
    .unwrap();
    for i in 0..8 {
        fs::write(
            ws.join(format!("src/routing/handler_{i}.rs")),
            format!(
                "/// HTTP route handler shard {i}.\npub fn dispatch_route_shard_{i}(req_id: u64) -> u64 {{ req_id + {i} }}\n"
            ),
        )
        .unwrap();
    }

    let canon = fs::canonicalize(&ws).unwrap();

    // 1. Cold pass parses all 12 files.
    let indexed1 = index_workspace_ast(&canon, &canon, None);
    assert_eq!(indexed1.len(), 12);
    assert_eq!(ast_cache_parse_count(&ws), 12);

    // 2. Warm repeat pass parses strictly 0 files!
    let indexed2 = index_workspace_ast(&canon, &canon, None);
    assert_eq!(indexed2.len(), 12);
    assert_eq!(ast_cache_parse_count(&ws), 12);

    // 3. Edit strictly 1 file -> re-parses strictly 1 file!
    fs::write(
        ws.join("src/routing/handler_5.rs"),
        "/// Rate-limits burst webhook deliveries with token bucket refill.\npub fn enforce_webhook_token_bucket(tenant_id: &str) -> bool { !tenant_id.is_empty() }\n",
    )
    .unwrap();
    let indexed3 = index_workspace_ast(&canon, &canon, None);
    assert_eq!(indexed3.len(), 12);
    assert_eq!(
        ast_cache_parse_count(&ws),
        13,
        "editing 1 file must re-parse strictly 1 file"
    );

    // 4. `tofu-harness-index` HybridIndex symbol/semantic search returns top-3 exact spans in <10ms!
    let t0 = Instant::now();
    let (out, is_err) = tool_grep_search(
        &ws,
        &json!({
            "query": "verify jwt bearer token signature",
            "mode": "semantic",
            "max_results": 3
        }),
    );
    let warm_search_elapsed = t0.elapsed();
    assert!(!is_err, "{out}");
    let top3_lines: Vec<&str> = out.lines().collect();
    assert!(
        top3_lines
            .iter()
            .take(3)
            .any(|l| l.contains("src/auth/jwt_verifier.rs:2-4")
                && l.contains("verifyJwtBearerToken")),
        "expected exact span in top-3:\n{out}"
    );
    assert!(
        warm_search_elapsed.as_millis() < 10,
        "warm HybridIndex symbol search should run in <10ms, took {:?}",
        warm_search_elapsed
    );

    // Also verify the freshly edited 1-file symbol is immediately searchable in top-3!
    let hits = search_workspace_symbols(&canon, &canon, "webhook token bucket", None, 3).unwrap();
    assert!(!hits.is_empty());
    assert_eq!(hits[0].rel, "src/routing/handler_5.rs");
    assert_eq!(hits[0].name, "enforce_webhook_token_bucket");
    assert_eq!(hits[0].start_line, 2);

    // Verify camelCase/snake_case cross-language symbol retrieval in `symbol` mode.
    let (ts_out, ts_err) = tool_grep_search(
        &ws,
        &json!({"query": "exchange pkce authorization code", "mode": "symbol", "max_results": 3}),
    );
    assert!(!ts_err, "{ts_out}");
    assert!(
        ts_out.contains("src/auth/oauth_pkce.ts:2-4")
            && ts_out.contains("exchangePkceAuthorizationCode"),
        "{ts_out}"
    );

    let _ = fs::remove_dir_all(&ws);
    assert!(prune_ast_caches() >= 1);
}
