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
use tofu_core_rs::engine::tools::lsp::{tool_code_symbols, tool_code_symbols_with_server_command};
use tofu_core_rs::engine::tools::repo_map::{index_workspace_ast, tool_repo_map};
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
