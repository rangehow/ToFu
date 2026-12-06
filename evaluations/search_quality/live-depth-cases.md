# Live depth cases

This is a small, model-free live check of the evidence-first search path. It is
not a benchmark, a leaderboard, or an answer-quality score. Its purpose is to
show what the tool actually delivered for representative research questions:
which pages were read, how many exact source passages survived the output
budget, and whether the facts named in the question are present as text.

## Harness

`packages/tofu-core-rs/tests/live_search_cases.rs` launches the production
`tofu-mcp-host` for discovery and calls the resident `web_search` tool at
`depth=deep`. The test is opt-in:

```sh
TOFU_LIVE_SEARCH=1 \
TOFU_MCP_HOST_BIN=/path/to/tofu-mcp-host \
TOFU_LIVE_PROXY=http://proxy-host:port \
cargo test --manifest-path packages/tofu-core-rs/Cargo.toml \
  --test live_search_cases -- --nocapture
```

The proxy value is supplied by the operator and is not part of the repository.
`TOFU_LIVE_CASE=<id>` runs one case. Full receipts and `summary.txt` are written
under the system temp directory. The test makes no model call.

## Recorded run (2026-12-06)

Environment: Linux, one HTTP proxy route, `tofu-mcp-host` built from this
worktree, `depth=deep`, `max_chars=18,000`, 25 s per source read. The harness
now keeps one host process for all six cases, like the resident execution host,
so engine failure health survives between cases. Each row is one case;
`sources` counts `URL:` lines in the delivered dossier.

| Case | Question area | Wall ms | Sources | Coverage | Named facts present |
|---|---|---:|---:|---|---|
| `wcag-target` | WCAG 2.2 SC 2.5.8 target size | 28,405 | 15 | 10/10 | 2/2 |
| `postgres-isolation` | PostgreSQL Repeatable Read phantoms | 15,828 | 7 | 9/9 | 2/2 |
| `boe-ley-39-2015` | BOE Ley 39/2015 artículo 14 | 17,287 | 6 | 2/9 | 2/2 |
| `hko-typhoon` | Hong Kong Observatory signal names/directions | 16,321 | 6 | 14/19 | 2/2 |
| `eu-data-act` | EU Data Act Article 50 dates | 10,397 | 40 | 8/8 | 2/2 |
| `databricks-university` | Databricks university recruiting audiences | 12,476 | 5 | 6/6 | 2/2 |

The first case is cold and pays the full engine wave; later cases stop waiting
for recently failed engines after another engine returns a nonempty result. The
previous six-case run with a fresh host per case took 230 s in total; this run
took 101 s. The Data Act case quoted 34 official ELI passages and 6 additional
pages. The cases were not identical in engine state, so this is a delivery
measurement, not a controlled latency benchmark.

The facts were checked as literal text in the delivered dossier. For example,
the WCAG receipt contains both `24 by 24 CSS pixels` and the spacing exception;
the Data Act receipt contains `12 September 2025` and `12 September 2026`; the
HKO receipt contains `八號烈風或暴風信號`; the BOE and Databricks receipts
contain their exact requested values. Literal presence is not semantic
entailment, and this run does not grade a model's final answer.

## What the cases exposed and changed

- **Unverified search candidates were not being read.** Several cases had
  relevant candidates but zero established rows, so the first version read no
  page at all. The managed search now returns unverified candidates as discovery
  hints, and the resident tool reads them up to the caller's existing
  `max_results` allowance. Their evidence keeps `Source: search candidate`.
- **The WCAG spec selected change-log lines instead of the criterion section.**
  Query identifiers such as `2.5.8` now act as section locators; the passages
  under `Success Criterion 2.5.8 Target Size (Minimum)` are kept together,
  including the 24 by 24 default and the spacing exception.
- **The Data Act dossier missed the two application dates.** Explicit dates are
  now their own facets, and plain `Article 50` labels open a section when the
  page title or URL matches the act identifier. The official ELI page is also a
  deterministic route for `(EU) YYYY/NNNN` questions.
- **EUR-Lex sometimes answers HTTP 202 with an empty body.** The Wayback
  availability API often returns that 202 capture as "closest"; the fallback
  now asks the CDX index for the newest `statuscode:200` capture and reads that
  snapshot instead. Receipts retain the `Archived:` timestamp.
- **The HKO page needed CJK section context.** A heading whose normalized text
  is contained in the query is now a section locator, so the tropical-cyclone
  warning section is read as a unit rather than as isolated bigrams.
- **A fresh host paid the whole engine wave every run.** Native search now
  remembers per-engine failure health for 120 s. An engine that failed recently
  still runs as a probe, but the wave stops waiting for it once another engine
  has returned a nonempty result. Later cases in the shared-host run took roughly
  10-17 s instead of 22-49 s. The first cold case still pays the full wave.
  Wikipedia also joins the default keyless engines; Hacker News and Stack
  Overflow remain explicit choices.

## Limits

One live run under one proxy is not availability or quality evidence. Search
engines, publisher anti-bot behavior and Internet Archive coverage change.
`official=0` in this run means the official-site/Wikidata route did not produce
the final quoted unit for these cases; deep-link, search-candidate and archive
paths did. The BOE coverage number is low because the selected pages supported
the asked facts without matching most remaining terms; coverage is lexical facet
coverage, not answer completeness. Run a new cohort for a new environment and
keep its receipts rather than reusing this table as a benchmark.
