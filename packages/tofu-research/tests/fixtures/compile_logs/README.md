# Compile-log fixtures (real pdflatex / natbib / latexmk)

These fixtures are verbatim diagnostics produced by the project toolchain
(`pdfTeX 3.141592653-2.6-1.40.25`, TeX Live 2023/Debian) to pin
`tofu_research::research::document::parse_compile_logs` against the real
79-column TeX log wrapping rule (`max_print_line = 79`, hard breaks inside
tokens with no continuation marker).

| Fixture | Real producer | Covers |
| --- | --- | --- |
| `pdflatex_natbib_keys_1_95.log.txt` | `pdflatex` on an `article` + `natbib` document | `LaTeX Warning: Reference` and `Package natbib Warning: Citation` for numeric and author-year keys at every length 1..=95, including the natbib `on`/`page` wrap and key-identity wraps past 53/45 columns |
| `pdflatex_kernel_citations_wrapped.log.txt` | `pdflatex` without `natbib` | `LaTeX Warning: Citation` suffix splits (34..=53 columns) and key wraps past 54 columns |
| `pdflatex_duplicate_labels_wrapped.log.txt` | second `pdflatex` pass | `LaTeX Warning: Label ... multiply defined` with a split suffix and a mid-key wrap |
| `latexmk_resolved_long_keys.log.txt` | `latexmk -pdf` + BibTeX | multi-pass transcript whose early passes carry wrapped undefined ref/citation warnings while the final pass is clean |
| `latexmk_partial_long_keys.log.txt` | `latexmk -pdf` + BibTeX | multi-pass transcript whose final pass still warns only the permanently unresolved wrapped ref/citation keys |

Regeneration notes (run in a scratch directory, then copy the emitted log):

- `pdflatex_natbib_keys_1_95.log.txt`: emit `\ref{...}` and `\citep{...}` for both
  `"0123456789"`-repeating numeric keys and `smith2020`+`a..z` author-year
  keys truncated to each length 1..=95, then run one
  `pdflatex -interaction=nonstopmode main.tex` and keep `main.log`.
- `pdflatex_kernel_citations_wrapped.log.txt`: `\cite` the selected lengths
  `1,12,13,24,25,32,33,34,40,41,52,53,54,55,65,79,95` without `natbib`.
- `pdflatex_duplicate_labels_wrapped.log.txt`: `\label` a 40-character key
  (`dup:` + `a`*36) and a 90-character key (`dup:` + `b`*86) twice each, run
  `pdflatex` twice, and keep the second `main.log`.
- `latexmk_*.log`: capture `latexmk -norc -pdf -no-shell-escape
  -interaction=nonstopmode -halt-on-error main.tex` stdout+stderr; the final
  `This is pdfTeX` banner starts the final pass that `parse_compile_logs`
  analyzes.

Do not hand-edit the wrapping in these files: tests assert the real physical
line breaks (for example `"' on\n page"` and a 79-column prefix of a long key)
are present.
