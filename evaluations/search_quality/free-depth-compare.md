# Free depth comparison

This is the paired delivery protocol for free web research. It compares what
each system's search/read tool actually returned on the same frozen questions:
literal facts present, authority-host hints, wall time, failures and declared
cost. It is not an answer-quality score and not a leaderboard.

## Frozen cases

`free-depth-cases.json` is `free-depth-cases-v1` (2026-12-06): six multilingual
official-source questions with two literal fact strings and one authority host
each. Freeze the manifest before any arm runs; changing a query, fact or host
starts a new cohort.

## Arm input

Each arm writes one JSONL record per case:

```json
{"case_id":"wcag-target","output":"the exact tool output","elapsed_ms":1234,
 "error":false,"provider":"tofu-free","cost_usd":0}
```

`output` is the text the model saw from the search/read tool, not a generated
final answer. `elapsed_ms` is the tool call's wall time. `cost_usd` is the
declared search charge for that call; zero is explicit. Missing cases stay in
the denominator.

## Run Tofu free

The opt-in live case harness writes `results.jsonl`:

```sh
TOFU_LIVE_SEARCH=1 \
TOFU_MCP_HOST_BIN=/path/to/tofu-mcp-host \
TOFU_LIVE_PROXY=http://proxy-host:port \
cargo test --manifest-path packages/tofu-core-rs/Cargo.toml \
  --test live_search_cases -- --nocapture
```

Then compare one or more arms:

```sh
node evaluations/search_quality/free-depth-compare.mjs \
  --manifest evaluations/search_quality/free-depth-cases.json \
  --arm tofu-free=/path/to/tofu/results.jsonl \
  --arm opencode=/path/to/opencode/results.jsonl \
  --arm pi=/path/to/pi/results.jsonl \
  --out /path/to/report
```

## OpenCode and Pi arms

Use the same six prompts and record the **raw search/read tool output**, not the
assistant's prose. Do not replace a missing tool result with model memory.

- **OpenCode**: use its web search tool and, when the product's workflow requires
  it, the page-read tool. Record whether the workspace Console hosted search was
  used (currently $0.01 per successful search) or a BYOK provider key. Keep the
  tool-surface and permission settings fixed across cases.
- **Pi**: use `pi-web-access` or `pi-wsearch` with a frozen provider order and
  the same free-tier/key configuration for every case. Record which provider
  answered and whether a quota/rate-limit changed the available path.

The comparator does not invoke either product. This keeps provider credentials,
permissions and billing decisions with the operator.

## Recorded paired run (2026-12-07)

`runs/2026-12-07-free-depth-paired/` keeps the first run: Tofu 11/12, Pi 12/12,
Tofu mean 9,867 ms, Pi mean 2,714 ms. Tofu's gap was WCAG 2.5.8, where every
free engine was unavailable or irrelevant (Bing unrelated, Brave/Marginalia
429, DuckDuckGo 202, Mwmbl no shared route, Wikipedia only the overview).

`runs/2026-12-07-free-depth-paired-exa-fallback/` keeps the fallback run: both
arms 12/12, 0 errors, $0; Tofu mean 9,748 ms, Pi mean 2,714 ms. The managed
search now retries a keyless engine through the ordinary HTTP client when the
shared route authority has no route (fixing Mwmbl), and calls keyless Exa MCP
only when no self-hosted engine produced an established row. WCAG reaches 2/2
and 10/10 coverage. Accuracy is matched on this cohort; the hosted content path
is still much faster because Tofu reads multiple self-hosted pages for exact
passages while Pi's Exa MCP returns content in one call. Tofu's dossier adds
exact passages, facets, coverage gaps and official-source provenance; the Pi
output is a compiled content view with source URLs. The Exa free tier can
change, and this is not a leadership claim.

`runs/2026-12-07-free-depth-paired-highlight-stop/` keeps the shared-highlight
run: both arms 12/12, 0 errors, $0; Tofu mean 4,706 ms, Pi mean 2,714 ms. The
same `EvidencePage` coverage function now stops candidate reads as soon as all
facets are covered, standalone links no longer count as coverage, official
routing no longer gates readable candidates, and Exa MCP supplies result text
when a free row has no content. This cut the self-hosted mean from 9,748 ms to
4,706 ms without losing a fact. Databricks is below the Pi arm's
time; HKO is 1.4 s slower; WCAG and EU still take longer. The content lane is a free-tier hosted
dependency, not a mandatory paid API.

`runs/2026-12-08-free-depth-v2/` keeps the broad twelve-case cohort (v1 plus
RFC 9110, Python 3.13, WHO malaria, NTA Japan, Grundgesetz Art. 1 and SEC Rule
10b-5). The first broad run raced free discovery against the content lane; it
was faster but lost evidence quality (EU 3/8 coverage, WHO/SEC host hints), so
the race was reverted. The current flow calls keyless Exa MCP only when the
free rows' content does not cover every facet, and the owner archive is checked
before any network call. Both arms returned 24/24 facts, 0 errors and $0. Tofu
mean 3,388 ms, Pi mean 2,709 ms; the v1 subset is 3,970 ms versus 2,714 ms.
Tofu keeps 12/12 authority hosts (Pi 11/12). EU is 8/8 at 2.4 s; WCAG is the
remaining slow case at 6.8 s with 9/10 coverage. With repeat queries, exact
archive reuse returns EU in 466 ms and PostgreSQL in 46 ms. The live harness
loads the manifest with `TOFU_LIVE_MANIFEST`, so widening coverage does not
edit Rust case tables.

## Limits

- Literal substring presence is not semantic entailment, answer correctness or
  citation support.
- An authority host appearing in output is a discovery hint, never document
  credit; the relevant page may not have been read.
- Different tool surfaces, model calls or budgets make a paired run
  non-comparable. The report says what it observed, not why.
- Failed, timed-out and missing cases remain visible; excluding them would
  manufacture a better score.
- Search prices, free tiers and anti-bot behavior change. Preserve the arm's
  configuration and raw receipts with the report.
