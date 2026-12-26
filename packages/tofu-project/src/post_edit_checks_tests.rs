use super::*;

#[test]
fn jsonc_and_diagnostics() {
    let text = "{\n  // note\n  \"a\": 1, /* inline */ \"b\": 2,\n}";
    assert!(json_parses(text).0);
    let bad = "{\n/* multi\nline */\n\"x\": 1 oops\n}";
    let (ok, err) = json_parses(bad);
    assert!(!ok);
    assert_eq!(err.unwrap().lineno, 4);

    let diags = classify_c_diagnostics(
        "<stdin>:3:5: error: expected ';' after expression\nhdr.h:9:1: error: unknown\n",
        1,
    );
    assert_eq!(
        diags,
        Some(vec![(3, "expected ';' after expression".to_owned())])
    );
}

#[test]
fn toml_validator_accepts_repo_cargo_manifests_and_catches_errors() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for rel in [
        "Cargo.toml",
        "packages/tofu-project/Cargo.toml",
        "packages/tofu-core-rs/Cargo.toml",
    ] {
        let text = fs::read_to_string(repo.join(rel)).unwrap();
        let (ok, err) = toml_parses(&text);
        assert!(ok, "{rel} failed TOML validation: {err:?}");
    }

    let valid = r#"
[package]
name = "demo"
version = "0.1.0"
published = 2026-12-16T10:20:30Z
hex = 0xdead_beef
pi = 3.141_59
inf_val = +inf
notes = """
hello \
world"""
raw = '''a\nb'''
inline = { a = 1, b.c = true }

[a.b]
x = 1

[a]
y = 2

[[items]]
name = "one"
[[items]]
name = "two"
"#;
    assert_eq!(toml_parses(valid), (true, None));

    // Broken TOML: missing closing quote
    let (ok1, err1) = toml_parses("[package]\nname = \"unclosed\n");
    assert!(!ok1);
    assert_eq!(err1.as_ref().unwrap().lineno, 2);

    // Broken TOML: duplicate key
    let (ok2, err2) = toml_parses("[package]\nname = \"a\"\nname = \"b\"\n");
    assert!(!ok2);
    assert!(err2.as_ref().unwrap().msg.contains("duplicate key"));

    // Broken TOML: unquoted bare string value
    let (ok3, err3) = toml_parses("key = not-a-date\n");
    assert!(!ok3);
    assert!(err3.is_some());

    // Broken TOML: duplicate explicit table header
    let (ok4, err4) = toml_parses("[sec]\na = 1\n[sec]\nb = 2\n");
    assert!(!ok4);
    assert!(err4.as_ref().unwrap().msg.contains("duplicate table"));

    let note = toml_check("Cargo.toml", None, "[package\nname = \"x\"\n");
    assert!(note.contains("TOML CHECK:"), "{note}");
}

#[test]
fn yaml_validator_accepts_real_repo_yaml_and_catches_syntax_errors() {
    let valid_complex = r#"
%YAML 1.2
---
name: CI Pipeline
on:
  push:
branches: [main, "release/*"]
defaults: &defs
  timeout: 30
jobs:
  build:
<<: *defs
env:
  URL: https://example.com:8443/path
  MSG: "hello: world"
  SINGLE: 'it''s fine: ok'
steps:
  - name: Run build
    run: |
      echo "tabs	ok inside block scalar"
      if [ 1 -eq 1 ]; then
        echo "foo: bar"
      fi
  - name: Second step
    run: >-
      folded
      scalar
...
"#;
    assert_eq!(yaml_parses(valid_complex), (true, None));

    // Walk real `.yml` / `.yaml` files in repo to guarantee zero false positives.
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for dir in [repo.join(".github/workflows"), repo.join("contracts")] {
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("yml" | "yaml")
                ) {
                    let text = fs::read_to_string(&path).unwrap();
                    let (ok, err) = yaml_parses(&text);
                    assert!(
                        ok,
                        "real repo YAML {} failed validation: {err:?}",
                        path.display()
                    );
                }
            }
        }
    }

    // Tab indentation error
    let (ok_tab, err_tab) = yaml_parses("root:\n\tchild: 1\n");
    assert!(!ok_tab);
    assert_eq!(err_tab.as_ref().unwrap().lineno, 2);
    assert!(err_tab.as_ref().unwrap().msg.contains("tabs"));

    // Unclosed flow bracket
    let (ok_flow, err_flow) = yaml_parses("items: [1, 2, 3\n");
    assert!(!ok_flow);
    assert!(err_flow.as_ref().unwrap().msg.contains("unclosed"));

    // Unclosed quote
    let (ok_q, err_q) = yaml_parses("name: \"unterminated\n");
    assert!(!ok_q);
    assert!(err_q.as_ref().unwrap().msg.contains("unterminated"));

    // Duplicate key in same mapping
    let (ok_dup, err_dup) = yaml_parses("a:\n  x: 1\n  x: 2\n");
    assert!(!ok_dup);
    assert!(err_dup
        .as_ref()
        .unwrap()
        .msg
        .contains("duplicate mapping key"));

    // Unquoted `: ` in plain mapping value
    let (ok_col, err_col) = yaml_parses("title: foo: bar\n");
    assert!(!ok_col);
    assert!(err_col.is_some());

    // Bad dedent
    let (ok_ded, err_ded) = yaml_parses("a:\n    b: 1\n  c: 2\n");
    assert!(!ok_ded);
    assert!(err_ded.as_ref().unwrap().msg.contains("bad indentation"));

    let note = yaml_check("config.yaml", None, "items: [1, 2}\n");
    assert!(note.contains("YAML CHECK:"), "{note}");
}

#[test]
fn ccdb_build_command_handles_compile_commands_and_standalone_fallback() {
    let dir = std::env::temp_dir().join(format!(
        "tofu-ccdb-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src")).unwrap();
    let src = dir.join("src/main.c");
    fs::write(&src, "int main(void) { return 0; }\n").unwrap();
    clear_ccdb_cache();

    // Without compile_commands.json -> standalone fallback
    let standalone = build_c_syntax_check_command(&src, &dir).unwrap();
    assert!(!standalone.from_ccdb);
    assert_eq!(standalone.lang, "c");
    assert_eq!(standalone.args.last().map(String::as_str), Some("-"));

    // With compile_commands.json (including ccache wrapper)
    let ccdb = json!([
        {
            "directory": dir.to_string_lossy(),
            "file": "src/main.c",
            "arguments": ["ccache", "gcc", "-std=c11", "-DTEST_FLAG=1", "-c", "src/main.c", "-o", "main.o"]
        }
    ]);
    fs::write(dir.join("compile_commands.json"), ccdb.to_string()).unwrap();
    clear_ccdb_cache();

    let from_db = build_c_syntax_check_command(&src, &dir).unwrap();
    assert!(from_db.from_ccdb);
    assert_eq!(from_db.compiler, "gcc");
    assert!(from_db.args.contains(&"-std=c11".to_owned()));
    assert!(from_db.args.contains(&"-DTEST_FLAG=1".to_owned()));
    assert!(!from_db.args.contains(&"-c".to_owned()));
    assert!(!from_db.args.contains(&"main.o".to_owned()));
    assert_eq!(from_db.args.last().map(String::as_str), Some("-"));

    let _ = fs::remove_dir_all(&dir);
}
