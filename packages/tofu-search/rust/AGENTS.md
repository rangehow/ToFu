# Native search crate

Package owner guide: [`../AGENTS.md`](../AGENTS.md).

This directory is the `tofu-search-native` crate (`tofu-search-cli` and
`tofu-search-mcp`); the package guide covers scope, boundaries and verification.

Key decomposed entry points: `src/http_fetch/` (9 modules: `mod`, `config`,
`engine_adapters`, `engine_parsers`, `orchestrator`, `page_fetch`, `verticals`,
`citations_verify`, `tests`), `src/html/`, `src/bm25.rs`, `src/lexical.rs`,
`src/passages.rs`, `src/evidence.rs`.

## Performance decisions (passages, lexical/BM25, evidence, HTML)

- **Problem**:
  - `src/passages.rs` (`select_relevant_passages`) rebuilt a `BinaryHeap` over all unselected candidates on every greedy step and recomputed pairwise Jaccard similarity from scratch ($O(K^2 C |T|)$), while materializing `&[char]` slices back to `String` and calling `tokens.join(" ")` per candidate.
  - `src/lexical.rs` and `src/bm25.rs` allocated a `Vec<String>` per document for every BM25 scoring pass, ran full Unicode NFKC/casefold over ASCII spans, and recomputed `idf` inside the document loop.
  - `src/evidence.rs` re-normalized facets and plural/singular term variants per unit, double-scanned text for `tokenize` + `matching_text`, re-evaluated unchanged headings, and linearly scanned `dossier.units` by value equality.
  - `src/html/{tokenizer.rs,tree.rs,extract.rs}` decoded whole documents into `Vec<char>`, performed 15+ full-DOM sanitization/query passes with $O(M^2)$ `decompose`, walked `content` twice during `extract_links`, and materialized full-region text during `rendering_signals` just to test `loading_stub`.
- **Decision**:
  - Replaced exhaustive greedy rescanning in `src/passages.rs` with exact Minoux CELF lazy greedy + per-candidate `(max_sim, checked_epoch)` incremental similarity tracking, dense query-term IDs, and `byte_of_char` slicing (`celf_matches_exhaustive_greedy_bit_for_bit` verifies 100% bit-identical selection order and tie-breaking).
  - Added streaming `visit_tokens` (ASCII zero-alloc fast path, `match` stop-word check, ASCII-span bypass around non-ASCII NFKC runs) and `tokenize_and_matching_text` in `src/lexical.rs`, driving `src/bm25.rs` with flat TF storage, hoisted `idf`, and an exact query-derived length/first-byte filter.
  - Precomputed `CompiledFacet` variants, fused unit tokenization, cached heading matches across consecutive units, and tracked `selected_mask: Vec<bool>` in `src/evidence.rs`.
  - Migrated `src/html/tokenizer.rs` to `&str`/byte offsets with single-pass start-tag parsing, added `Dom::attr_cow` / short-circuiting `find_named` / `visit_text` / `FxHashMap` `open_counter` in `src/html/tree.rs`, and collapsed sanitization + `body` + main-region + rendering-signal discovery into one in-place pre-order `sanitize_and_scan` pass in `src/html/extract.rs` with single-pass `supplements`, short-circuiting `region_is_readable_primary`, and subtree-skipping `extract_links`.
- **Alternatives considered**:
  - Approximate / top-k candidate pruning in `passages.rs` or `bm25.rs` was rejected under Principle 5 (zero tuning hyperparameters) and strict bit-identical output parity with the reference greedy selector.
  - Replacing the HTML tokenizer with an external parser crate was rejected to keep BeautifulSoup 4.15 `html.parser` quirk parity intact.
- **Measured `--release` results** (`#[ignore = "perf benchmark"]` tests, all FNV-64 / float-XOR parity checksums bit-identical):
  - `select_relevant_passages` (104 KB doc, 180 paragraphs): `10.254 ms/call` → **`2.227 ms/call`** (**4.60× faster**).
  - `bm25_scores` (200 docs × ~8 KB, 8 terms): `61.198 ms/call` → **`12.312 ms/call`** (**4.97× faster**).
  - `build_dossier` (10 pages × ~50 KB): `52.73 ms/call` → **`19.89 ms/call`** (**2.65× faster**).
  - `html::extract_document` (589 KB HTML, ~12k nodes): `35.00 ms/call` → **`17.78 ms/call`** (**1.97× faster**).
