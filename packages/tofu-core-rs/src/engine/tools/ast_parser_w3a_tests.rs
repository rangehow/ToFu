//! W3A regression tests (and relocated Go/C-like test) for `ast_parser`.

use super::*;

#[test]
fn go_and_clike_ast_extract_receivers_namespaces_and_methods() {
    let go_src = r#"
package engine

import (
    "context"
    "pkg/store"
)

type Server struct {
    addr string
}

func (s *Server) Start(ctx context.Context) error {
    return store.Boot(ctx)
}

func NewServer(addr string) *Server {
    return &Server{addr: addr}
}
"#;
    let go = parse_file(go_src, Language::Go);
    let start = go.symbols.iter().find(|s| s.name == "Start").unwrap();
    assert_eq!(start.kind, SymbolKind::Method);
    assert_eq!(start.qualified_name, "Server.Start");
    assert_eq!(start.parent.as_deref(), Some("Server"));
    assert!(go.imports.iter().any(|e| e.raw_path == "pkg/store"));

    let cpp_src = r#"
#include <vector>
#include "core/ledger.hpp"

namespace tofu {
class Engine {
public:
    void run(int step) {
        step_internal(step);
    }
};
}
"#;
    let cpp = parse_file(cpp_src, Language::CLike(CLikeFlavor::CCpp));
    let run_m = cpp.symbols.iter().find(|s| s.name == "run").unwrap();
    assert_eq!(run_m.kind, SymbolKind::Method);
    assert_eq!(run_m.qualified_name, "tofu::Engine::run");
    assert!(cpp.imports.iter().any(|e| e.raw_path == "core/ledger.hpp"));
}

#[test]
fn deeply_nested_blocks_never_overflow_stack_across_rust_ts_and_clike() {
    let depth = 10_000;

    let rust_braces = format!("{}{}", "{ ".repeat(depth), "}".repeat(depth));
    let _ = parse_file(&rust_braces, Language::Rust);
    assert!(check_syntax(&rust_braces, Language::Rust).is_empty());

    let rust_uses = format!("use a::{}leaf{};", "{ b::".repeat(2000), "}".repeat(2000));
    let _ = parse_file(&rust_uses, Language::Rust);

    let ts_ns = format!(
        "{}export function inner() {{}}{}",
        "namespace a { ".repeat(2000),
        "}".repeat(2000)
    );
    let _ = parse_file(&ts_ns, Language::TypeScript);

    let cpp_ns = format!(
        "{}void inner() {{}}{}",
        "namespace a { ".repeat(2000),
        "}".repeat(2000)
    );
    let _ = parse_file(&cpp_ns, Language::CLike(CLikeFlavor::CCpp));
}

#[test]
fn utf8_bom_and_unicode_identifiers_lex_and_parse_cleanly() {
    let rust_bom = "\u{FEFF}pub fn café() -> i32 {\n    let αβ = 1;\n    αβ\n}\n";
    let parsed_rs = parse_file(rust_bom, Language::Rust);
    let cafe = parsed_rs
        .symbols
        .iter()
        .find(|s| s.name == "café")
        .expect("BOM must not corrupt line-1 Rust function");
    assert_eq!(cafe.start_line, 1);
    assert_eq!(cafe.name_line, 1);
    assert_eq!(
        &rust_bom[cafe.start_byte..cafe.end_byte],
        "pub fn café() -> i32 {\n    let αβ = 1;\n    αβ\n}"
    );
    assert!(check_syntax(rust_bom, Language::Rust).is_empty());

    let py_bom = "\u{FEFF}def greet():\n    return 1\n";
    let parsed_py = parse_file(py_bom, Language::Python);
    assert!(
        parsed_py.symbols.iter().any(|s| s.name == "greet"),
        "BOM must not corrupt line-1 Python def: {:?}",
        parsed_py.symbols
    );
    assert!(check_syntax(py_bom, Language::Python).is_empty());

    // Non-ASCII punctuation (em-dash, smart quotes, emoji) must NOT be lexed as identifiers.
    let punct_src = "fn main() { let x = 1; /* ok */ }\n// done\n";
    let _ = parse_file(punct_src, Language::Rust);
    let unicode_punct = "let a = foo—bar; let b = “quoted”; let c = 😀;";
    let parsed_punct = parse_file(unicode_punct, Language::Rust);
    assert!(
        parsed_punct.references.iter().any(|r| r.name == "foo"),
        "foo must split at em-dash: {:?}",
        parsed_punct.references
    );
    assert!(
        parsed_punct.references.iter().any(|r| r.name == "bar"),
        "bar must split at em-dash: {:?}",
        parsed_punct.references
    );
    assert!(
        !parsed_punct
            .references
            .iter()
            .any(|r| r.name.contains('—') || r.name.contains('😀') || r.name.contains('“')),
        "non-alphabetic Unicode must not enter identifiers: {:?}",
        parsed_punct.references
    );
}

#[test]
fn language_same_family_separates_unrelated_clike_languages() {
    assert!(Language::CLike(CLikeFlavor::CCpp).same_family(Language::CLike(CLikeFlavor::CCpp)));
    assert!(Language::TypeScript.same_family(Language::TypeScript));
    assert!(Language::Rust.same_family(Language::Rust));

    assert!(!Language::CLike(CLikeFlavor::CCpp).same_family(Language::CLike(CLikeFlavor::Java)));
    assert!(!Language::CLike(CLikeFlavor::Java).same_family(Language::CLike(CLikeFlavor::Kotlin)));
    assert!(!Language::CLike(CLikeFlavor::Java).same_family(Language::CLike(CLikeFlavor::CSharp)));
    assert!(!Language::CLike(CLikeFlavor::CSharp).same_family(Language::CLike(CLikeFlavor::Swift)));
    assert!(!Language::CLike(CLikeFlavor::CCpp).same_family(Language::CLike(CLikeFlavor::Swift)));
}

#[test]
fn python_ast_tracks_indentation_nesting_decorators_and_triple_quotes() {
    let src = r#"
from pkg.core import (
    Engine,
    run_kernel as rk,
)
import os.path

class Pipeline:
    """
    def fake_in_docstring():
        pass
    """

    @staticmethod
    def build(
        name: str,
        retries: int = 3,
    ) -> "Pipeline":
        return Pipeline()

    async def execute(self, payload):
        return rk(payload)

def top_helper():
    return Pipeline.build("demo")
"#;
    let parsed = parse_file(src, Language::Python);
    let names: Vec<&str> = parsed.symbols.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["Pipeline", "build", "execute", "top_helper"]);

    let pipe = &parsed.symbols[0];
    let build = &parsed.symbols[1];
    let exec = &parsed.symbols[2];
    let helper = &parsed.symbols[3];
    assert_eq!(pipe.kind, SymbolKind::Class);
    assert_eq!(build.kind, SymbolKind::Method);
    assert_eq!(build.qualified_name, "Pipeline.build");
    assert_eq!(exec.kind, SymbolKind::Method);
    assert_eq!(exec.qualified_name, "Pipeline.execute");
    assert_eq!(helper.kind, SymbolKind::Function);
    assert!(helper.parent.is_none());
    assert!(pipe.end_line >= exec.end_line && pipe.end_line < helper.start_line);
    assert!(
        !parsed
            .references
            .iter()
            .any(|r| r.name == "fake_in_docstring"),
        "docstring leaked into references"
    );
    assert!(parsed
        .imports
        .iter()
        .any(|e| e.raw_path == "pkg.core" && e.imported_names.contains(&"Engine".to_owned())));
}
