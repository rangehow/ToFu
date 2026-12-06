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

`runs/2026-12-07-free-depth-paired/` keeps both raw JSONL sets and the paired
report. Tofu used the live Rust harness at `depth=deep`; Pi used
`pi-web-access` 0.48.0's MCP server with no keys, `web_search`,
`numResults=6`, `includeContent=true` and the default `auto` chain (Exa MCP
answered). Both used the same proxy and made no model call.

Pi returned 12/12 literal facts and Tofu returned 11/12, both with 0 errors and
$0 declared cost. Pi's mean tool time was 2,714 ms; Tofu's was 9,867 ms. Tofu's
one gap is WCAG 2.5.8, where every free engine was unavailable or irrelevant
(Bing returned an unrelated batch, Brave and Marginalia 429, DuckDuckGo 202,
Mwmbl had no shared-network route, and Wikipedia supplied only the overview).
The hosted Exa arm found the W3C page. That is both a real latency advantage
and a real availability difference on this cohort, not a passage-extraction
difference. Tofu's dossier adds exact passages, facets, coverage gaps and
official-source provenance; the Pi output is a compiled content view with
source URLs. The six frozen cases do not test the capabilities where those
differences matter, and the Exa free tier can change. Do not turn this run into
a leadership claim.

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
