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
| `pdflatex_label_package_delta_max_print_line_{60,79,100,120}.log.txt` | `max_print_line=<w> pdflatex` on `\ref{k*(w-26)Package delta}` | real TeX wraps exactly after the `k*(w-26)` key prefix, so the continuation line begins `Package delta'...`; a key may legitimately continue with a line that starts `Package ` and must be rejoined exactly |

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

## Synthetic mid-line fixtures (marked boundary)

The `synthetic_*.log.txt` files are **hand-built external-log shapes**, not
pdflatex output. Real LaTeX/natbib warnings go through
`\GenericWarning`/`\PackageWarning`, whose write starts with `^^J` newline
(`/usr/share/texlive/texmf-dist/tex/latex/base/latex.ltx` 6993-6998), so
standard real TeX transcript warnings begin at column 0; every warning in the
non-synthetic fixtures above was verified to start at column 0. A warning
appearing mid-line after a file-stack token (`(./main.tex ...LaTeX Warning:
Reference ...`) models a merged/preprocessed external transcript, and
`parse_compile_logs` still rejoins it only when the prefix is a TeX
file-stack token sequence (`(`path / `)`), never arbitrary prose.

| Fixture | Shape | Covers |
| --- | --- | --- |
| `synthetic_midline_file_prefix_wrapped_79.log.txt` | synthetic, 79-col hard wrap | `(./main.tex ` + spaces + `LaTeX Warning: Reference `foo'...` wrapped before `undefined`; old parser returned clean/empty |
| `synthetic_midline_file_prefix_unwrapped.log.txt` | synthetic, same line unwrapped | control showing the same mid-line warning already parsed when not wrapped |
| `synthetic_midline_long_keys_wrapped_79.log.txt` | synthetic, 79-col hard wrap | mid-line long reference key and natbib citation key crossing the 79-col boundary |
| `synthetic_midline_adjacent_records_79.log.txt` | synthetic, 79-col hard wrap | truncated mid-line warning followed by a wrapped warning record; next record must survive and the truncated line makes the log uncertain |
| `synthetic_ordinary_text.log.txt` | synthetic, ordinary transcript text | parentheses/file tokens and prose mentioning `Warning:` must stay clean and must not be stitched into keys |
| `synthetic_eof_truncated_{reference,citation,label,natbib_citation}_header.log.txt` | synthetic, EOF truncation | log ends exactly at `LaTeX Warning: Reference`, `LaTeX Warning: Citation`, `LaTeX Warning: Label`, or `Package natbib Warning: Citation` with no trailing space; must be uncertain and never clean |
| `synthetic_eof_truncated_midline_reference_header.log.txt` | synthetic, EOF truncation after file token | same truncation immediately after `(./main.tex `; must be uncertain and never clean |

The EOF-truncated header fixtures model a cut-off external log file; standard
TeX completes the warning line, so this is a synthetic truncation boundary.
Keys may contain spaces (`\label{a b}` is legal and real `pdflatex` emits the
space verbatim), which is why the real `pdflatex_label_package_delta_*`
fixtures legitimately have a continuation line starting with `Package `.
