# Compile-log fixtures (real pdflatex / natbib / latexmk)

These fixtures are verbatim diagnostics produced by the project toolchain
(`pdfTeX 3.141592653-2.6-1.40.25`, TeX Live 2023/Debian) to pin
`tofu_research::research::document::parse_compile_logs` against TeX's real
log wrapping rule: `write` output wraps at the installed `max_print_line`
column count (79 by default, configurable per environment and at least 60;
TeX refuses smaller values), hard-breaking inside tokens with no continuation
marker. The parser infers the fold width from the incomplete physical line, so
fixtures cover several widths.

| Fixture | Real producer | Covers |
| --- | --- | --- |
| `pdflatex_natbib_keys_1_95.log.txt` | `pdflatex` + `natbib`, default `max_print_line=79` | `LaTeX Warning: Reference` and `Package natbib Warning: Citation` for numeric and author-year keys at every length 1..=95, including the natbib `on`/`page` wrap and key-identity wraps past 53/45 columns |
| `pdflatex_kernel_citations_wrapped.log.txt` | `pdflatex` without `natbib`, default 79 | `LaTeX Warning: Citation` suffix splits (34..=53 columns) and key wraps past 54 columns |
| `pdflatex_duplicate_labels_wrapped.log.txt` | second `pdflatex` pass, default 79 | `LaTeX Warning: Label ... multiply defined` with a split suffix and a mid-key wrap |
| `pdflatex_natbib_max_print_line_100.log.txt` | `max_print_line=100 pdflatex` + `natbib` | 60/80/95-column numeric and author-year keys at a non-default width (suffix and mid-key splits shift with the width, including the `on`/`page` break at 62 characters) |
| `pdflatex_natbib_max_print_line_60.log.txt` | `max_print_line=60 pdflatex` + `natbib` | the narrowest TeX-legal width with mid-key wraps for the same shapes |
| `latexmk_resolved_long_keys.log.txt` | `latexmk -pdf` + BibTeX, default 79 | multi-pass transcript whose early passes carry wrapped undefined ref/citation warnings while the final pass is clean |
| `latexmk_partial_long_keys.log.txt` | `latexmk -pdf` + BibTeX, default 79 | multi-pass transcript whose final pass still warns only the permanently unresolved wrapped ref/citation keys |
| `latexmk_max_print_line_100_resolved.log.txt` | `max_print_line=100 latexmk -pdf` + BibTeX | clean final-pass convergence at a non-default width |
| `latexmk_max_print_line_100_partial.log.txt` | `max_print_line=100 latexmk -pdf` + BibTeX | final-pass wrapped warnings at a non-default width |

Key shapes: numeric keys repeat `0123456789`; author-year keys are
`smith2020` plus cycling `a..z`, both truncated to the requested length.

Regeneration notes (run in a scratch directory, then copy the emitted log):

- `pdflatex_natbib_keys_1_95.log.txt`: emit `\ref{...}` and `\citep{...}` for
  both shapes at every length 1..=95, run one
  `pdflatex -interaction=nonstopmode main.tex`, and keep `main.log`.
- `pdflatex_natbib_max_print_line_{60,100}.log.txt`: emit both shapes at
  lengths `1,5,6,13,14,26,27,34,35,45,60,62,80,95` (width 60) or
  `1,13,36,45,46,53,54,60,62,66,67,74,75,80,95` (width 100) with
  `max_print_line=<width> pdflatex -interaction=nonstopmode main.tex`.
- `pdflatex_kernel_citations_wrapped.log.txt`: `\cite` the selected lengths
  `1,12,13,24,25,32,33,34,40,41,52,53,54,55,65,79,95` without `natbib`.
- `pdflatex_duplicate_labels_wrapped.log.txt`: `\label` a 40-character key
  (`dup:` + `a`*36) and a 90-character key (`dup:` + `b`*86) twice each, run
  `pdflatex` twice, and keep the second `main.log`.
- `latexmk_*.log.txt`: capture `latexmk -norc -pdf -no-shell-escape
  -interaction=nonstopmode -halt-on-error main.tex` stdout+stderr (prefix
  `max_print_line=100` for the width-100 fixtures); the final `This is
  pdfTeX` banner starts the final pass that `parse_compile_logs` analyzes.

Do not hand-edit the wrapping in these files: tests assert the real physical
line breaks (for example `"' on\n page"` and width-column prefixes of long
keys) are present.
