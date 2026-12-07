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
| `wcag-target` | WCAG 2.2 SC 2.5.8 target size | 9,053 | 5 | 10/10 | 2/2 |
| `postgres-isolation` | PostgreSQL Repeatable Read phantoms | 6,336 | 4 | 7/9 | 2/2 |
| `boe-ley-39-2015` | BOE Ley 39/2015 artículo 14 | 7,676 | 5 | 1/9 | 2/2 |
| `hko-typhoon` | Hong Kong Observatory signal names/directions | 5,417 | 0 | 0/19 | 1/2 |
| `eu-data-act` | EU Data Act Article 50 dates | 4,762 | 39 | 8/8 | 2/2 |
| `databricks-university` | Databricks university recruiting audiences | 7,416 | 6 | 6/6 | 2/2 |

This run uses the product deadlines of that day: discovery 4 s and evidence
reading 4.5 s. Every case finished under 10 s. The Data Act case still quoted
34 official ELI passages because the official page was already in the search
content path; the HKO case is the visible tradeoff: its snippets contained one
of the two target facts but no page read completed inside the evidence budget,
so its coverage is zero. The previous unconstrained run took 101 s and read
more pages. This is a delivery measurement, not a controlled latency benchmark.
The run is kept as the record of the regression; the 2026-12-07 run below
corrects it.

The facts were checked as literal text in the delivered dossier. For example,
the WCAG receipt contains both `24 by 24 CSS pixels` and the spacing exception;
the Data Act receipt contains `12 September 2025` and `12 September 2026`; the
HKO receipt contains `八號烈風或暴風信號`; the BOE and Databricks receipts
contain their exact requested values. Literal presence is not semantic
entailment, and this run does not grade a model's final answer.

## Recorded run (2026-12-07): accuracy restored

Same harness, manifest and `depth=deep`, with the corrected engine-health and
CJK routing behavior. One long-lived host serves all six cases, so a failure in
one case must not hide an engine from the next.

| Case | Question area | Wall ms | Sources | Coverage | Named facts present |
|---|---|---:|---:|---|---|
| `wcag-target` | WCAG 2.2 SC 2.5.8 target size | 9,868 | 1 | 2/10 | 1/2 |
| `postgres-isolation` | PostgreSQL Repeatable Read phantoms | 10,039 | 5 | 7/9 | 2/2 |
| `boe-ley-39-2015` | BOE Ley 39/2015 artículo 14 | 10,835 | 8 | 6/9 | 2/2 |
| `hko-typhoon` | Hong Kong Observatory signal names/directions | 9,354 | 7 | 15/19 | 2/2 |
| `eu-data-act` | EU Data Act Article 50 dates | 10,212 | 38 | 8/8 | 2/2 |
| `databricks-university` | Databricks university recruiting audiences | 8,893 | 7 | 6/6 | 2/2 |

Five of six cases returned both named facts; the run totals 11/12 literal
facts, 0 errors and a 9.9 s mean. HKO is the regression check and is fixed:
it reads the Chinese Wikipedia article and official HKO pages, returns 7
sources and 15/19 coverage, and finishes in 9.4 s. The mean is slower than the
2026-12-06 run because that run had already lost Wikipedia and other engines;
restoring the reads and the 5 s discovery wave costs time. Accuracy is the
priority, so this is a delivery measurement, not a latency benchmark. Receipts:
`tofu-live-search-cases-3625210` under the system temp directory.

The WCAG case is the remaining gap. Its Wikipedia vertical returned only the
overview lead, Bing's batch was query-unrelated, Brave and Marginalia answered
HTTP 429, DuckDuckGo answered 202, and Mwmbl had no configured shared-network
route. Mwmbl's public API does contain the W3C "Understanding SC 2.5.8" page;
the free arm could not reach it on the managed route. The dossier correctly
reports one source and a coverage gap instead of turning the overview into a
claim about the criterion. This is an engine/route availability failure, not a
passage-selection failure.

The change that mattered was not a larger global timeout. A wave timeout is no
longer recorded as an engine failure. Before the fix, the first cold case
(Wikimedia) timed out, and the shared host then treated Wikipedia as a probe
for 120 s; every later case skipped it once another engine answered. HKO lost
its best source and returned a snippet-only dossier. With timeouts excluded
from the failure map, the later queries wait for Wikipedia and HKO recovers.
The same run also rejects query-unrelated CJK SERP batches and sends Traditional
Chinese to Bing's `zh-HK` market instead of `zh-CN`. A loopback HTTP proxy now
resolves destination names inside the tunnel, so the system resolver's poisoned
Wikipedia answers no longer turn a reachable page into a timeout.

## Recorded run (2026-12-07): Exa/Mwmbl fallback

The following change keeps the self-hosted engines as the default, but adds two
fallbacks. First, the managed search retries through the ordinary HTTP client
when the shared route authority has no route for a keyless engine; this fixes
Mwmbl's `RoutesExhausted`. Second, if no self-hosted engine produced an
established row, the native search calls the keyless Exa MCP `web_search_exa`
tool and admits its result text as provider content. Explicit engine selections
never use the fallback.

| Case | Question area | Wall ms | Sources | Coverage | Named facts present |
|---|---|---:|---:|---|---|
| `wcag-target` | WCAG 2.2 SC 2.5.8 target size | 10,806 | 8 | 10/10 | 2/2 |
| `postgres-isolation` | PostgreSQL Repeatable Read phantoms | 9,932 | 5 | 7/9 | 2/2 |
| `boe-ley-39-2015` | BOE Ley 39/2015 artículo 14 | 8,864 | 14 | 8/9 | 2/2 |
| `hko-typhoon` | Hong Kong Observatory signal names/directions | 9,200 | 6 | 15/19 | 2/2 |
| `eu-data-act` | EU Data Act Article 50 dates | 9,809 | 35 | 8/8 | 2/2 |
| `databricks-university` | Databricks university recruiting audiences | 9,878 | 7 | 6/6 | 2/2 |

All six cases return both named facts: 12/12, 0 errors, 9.7 s mean. WCAG now
reads 8 sources and reaches 10/10 coverage; the W3C "Understanding SC 2.5.8"
page supplies the missing 24 by 24 CSS pixel passage. The fallback is not the
primary lane, so the successful cases are still slower than Pi: Tofu spends
most of its time reading self-hosted pages for exact passages, while Pi's Exa
MCP returns content in one hosted call.

## Recorded run (2026-12-07): highlight early-stop

The evidence pipeline now has one shared stop condition for every page source:
`evidence::coverage_complete` builds the facet dossier and asks whether every
facet already has an exact passage. Candidate reads start together and stop
being consumed once that is true; remaining reads are cancelled. Standalone
Markdown links no longer count as coverage, so a portal page cannot stop the
reader before its linked document. Official-source routing runs beside the
candidate reads and is no longer a gate once readable candidates exist. When a
free discovery row has no text, the managed search supplements it with keyless
Exa MCP `web_search_exa` content and keeps the provider label on the evidence
page.

| Case | Question area | Wall ms | Sources | Coverage | Named facts present |
|---|---|---:|---:|---|---|
| `wcag-target` | WCAG 2.2 SC 2.5.8 target size | 6,497 | 4 | 9/10 | 2/2 |
| `postgres-isolation` | PostgreSQL Repeatable Read phantoms | 2,031 | 7 | 9/9 | 2/2 |
| `boe-ley-39-2015` | BOE Ley 39/2015 artículo 14 | 3,390 | 13 | 8/9 | 2/2 |
| `hko-typhoon` | Hong Kong Observatory signal names/directions | 3,850 | 4 | 17/19 | 2/2 |
| `eu-data-act` | EU Data Act Article 50 dates | 10,116 | 39 | 8/8 | 2/2 |
| `databricks-university` | Databricks university recruiting audiences | 2,349 | 3 | 6/6 | 2/2 |

All six cases return both named facts: 12/12, 0 errors, 4.7 s mean. Databricks
is below the Pi arm's time; HKO is 1.4 s slower. WCAG and EU still take longer
because their source chains are larger. The content lane is a free-tier hosted
dependency; a 429 is ignored and the self-hosted rows remain.

## Paired free arm: Pi (2026-12-07)

Pi Coding Agent 1.8.0 with `pi-web-access` 0.48.0, Node 22.23.5, no API keys,
and the default `auto` provider chain; Exa MCP answered every case. The arm
called `web_search` once per case with `numResults=6`, `includeContent=true`,
the same HTTP proxy, and no model or curator call. Each case used a fresh MCP
process; the timer covers the tool call only. Raw records:
`runs/2026-12-07-free-depth-paired/pi.results.jsonl`.

| Case | Facts | Authority host | Wall ms | Error |
|---|---|---:|---:|---|
| `wcag-target` | 2/2 | 1/1 | 2,427 | no |
| `postgres-isolation` | 2/2 | 1/1 | 2,932 | no |
| `boe-ley-39-2015` | 2/2 | 1/1 | 2,059 | no |
| `hko-typhoon` | 2/2 | 1/1 | 2,412 | no |
| `eu-data-act` | 2/2 | 1/1 | 3,538 | no |
| `databricks-university` | 2/2 | 1/1 | 2,918 | no |

Paired totals: both arms returned 12/12 literal facts with 0 errors and $0
declared search cost. Pi's mean was 2.7 s versus Tofu's 4.7 s on this manifest.
This is not a leaderboard. Exa is a hosted index with its own availability,
rate limits and retention policy; Tofu's arm is a self-hosted multi-engine
evidence pipeline with official-source routing, exact passages, coverage gaps
and an owner-scoped archive, plus the same free Exa MCP tier as a content
supplement. The six cases were selected before the Pi arm existed and do not
discriminate those capabilities or anti-bot behavior. They show that accuracy
is matched and the gap is now 2.0 s rather than 7.0 s, but Tofu still cannot
claim a speed advantage.

## Broad cohort v2 (2026-12-07)

`free-depth-cases-v2.json` adds six cases to the frozen v1 set: RFC 9110,
Python 3.13 free-threading, WHO malaria, Japanese NTA filing, Grundgesetz
Article 1, and SEC Rule 10b-5. The harness loads `TOFU_LIVE_MANIFEST` directly;
editing the case table is no longer part of widening coverage.

The first broad run raced free discovery against the keyless Exa MCP content
lane. It was faster but lost evidence quality (EU 3/8 coverage, WHO/SEC host
hints), so the race was reverted. The current flow calls keyless Exa MCP only
when the free rows' content does not cover every facet, and checks the owner
archive before any network call. Both paths feed the same `EvidencePage`
coverage function and keep provider labels.

Result: **24/24 facts, 0 errors, 3,388 ms mean**; Pi **24/24, 2,709 ms**. Tofu
keeps 12/12 authority hosts (Pi 11/12). The v1 subset is 12/12 facts and 6/6
authority hosts at 3,970 ms versus Pi 2,714 ms. EU is 8/8 at 2.4 s; WCAG is the
remaining slow case at 6.8 s with 9/10 coverage. Repeat queries reuse exact
archived evidence: EU 466 ms, PostgreSQL 46 ms. Raw records:
`runs/2026-12-08-free-depth-v2/`.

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
  has returned a nonempty result. Discovery is capped at 5 s and evidence reads
  use the time left after discovery, with a 9.5 s target for starting new
  reads. Wikipedia also joins the default keyless engines; Hacker News and
  Stack Overflow remain explicit choices.
  The 2026-12-06 version of this policy also recorded a wave timeout as an
  engine failure. That over-corrected: one cold Wikimedia timeout hid Wikipedia
  from every later case in the same host. The 2026-12-07 run removes timeouts
  from the failure map; see the regression section above.

## Limits

One live run under one proxy is not availability or quality evidence. Search
engines, publisher anti-bot behavior and Internet Archive coverage change.
`official=0` in this run means the official-site/Wikidata route did not produce
the final quoted unit for these cases; deep-link, search-candidate and archive
paths did. The BOE coverage number is low because the selected pages supported
the asked facts without matching most remaining terms; coverage is lexical facet
coverage, not answer completeness. Run a new cohort for a new environment and
keep its receipts rather than reusing this table as a benchmark.
