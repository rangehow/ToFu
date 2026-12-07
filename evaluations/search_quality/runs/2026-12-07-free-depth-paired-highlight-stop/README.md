# 2026-12-07 free-depth paired run (highlight early-stop)

Manifest: `free-depth-cases-v1` (`../../free-depth-cases.json`, frozen
2026-12-06). Six cases, two literal facts and one authority host each. This is
a delivery record, not a leaderboard.

## Arms

**tofu-free.** `tofu-mcp-host` built from the `feat/highlight-early-stop`
worktree, `depth=deep`, `max_chars=18000`, 25 s source-read config, one
long-lived host for all six cases, the operator's HTTP proxy. The evidence
pipeline now:

- treats query-facet coverage as the shared stop condition for any page text
  (`evidence::coverage_complete`);
- ignores standalone Markdown links as coverage, so a portal page cannot stop
  the reader before its linked document;
- reads candidate pages concurrently and stops consuming as soon as coverage
  is complete, cancelling the remaining reads;
- runs official-source routing as an enrichment beside candidate reads and
  does not wait for it once readable candidates exist;
- uses keyless Exa MCP `web_search_exa` as a content supplement when any
  discovery row lacks text, prioritizes content-bearing rows, and keeps the
  provider label (`Exa MCP`, `Bing`, `Wikipedia`, ...) on the evidence page.

`tofu-free.results.jsonl` is the harness output; `output` is the evidence
dossier the model would see, `elapsed_ms` is the whole `web_search` call.

**pi.** Pi Coding Agent 1.8.0 with `pi-web-access` 0.48.0, Node 22.23.5, no API
keys, default `auto` provider chain; Exa MCP answered every case. The arm called
the package's MCP server `web_search` once per case with `numResults=6`,
`includeContent=true`, the same HTTP proxy, and no model or curator call. Each
case used a fresh MCP process; `elapsed_ms` covers the tool call, not process
startup. `pi.results.jsonl` stores the text content the package returned.

## Observed

`paired.md` and `paired.json` are the comparator output. Both arms returned
12/12 literal facts, 0 errors and declared search cost $0. Tofu's mean was
4,706 ms; Pi's was 2,714 ms.

| Case | Facts | Sources | Coverage | Tofu ms | Pi ms |
|---|---:|---:|---|---:|---:|
| `wcag-target` | 2/2 | 4 | 9/10 | 6,497 | 2,427 |
| `postgres-isolation` | 2/2 | 7 | 9/9 | 2,031 | 2,932 |
| `boe-ley-39-2015` | 2/2 | 13 | 8/9 | 3,390 | 2,059 |
| `hko-typhoon` | 2/2 | 4 | 17/19 | 3,850 | 2,412 |
| `eu-data-act` | 2/2 | 39 | 8/8 | 10,116 | 3,538 |
| `databricks-university` | 2/2 | 3 | 6/6 | 2,349 | 2,918 |

The shared coverage stop and content lane cut the mean from 9,748 ms to
4,706 ms without losing a fact. Databricks is below the Pi arm's
time; HKO is 1.4 s slower; WCAG and EU still take longer because their source chains are
larger. The Exa MCP content lane is a free-tier hosted dependency; a 429 is
ignored and the self-hosted rows remain.

## Limits

Literal substring presence is not semantic entailment, answer correctness or
citation support. An authority host in the output is a discovery hint, not
document credit. Coverage is lexical facet coverage, not answer completeness.
The Pi arm and the Exa content lane depend on a hosted index whose free tier,
rate limits, retention and availability can change. One run under one proxy is
not availability or quality evidence.

## Reproduce

```sh
# Tofu
TOFU_LIVE_SEARCH=1 \
TOFU_MCP_HOST_BIN=/path/to/tofu-mcp-host \
TOFU_LIVE_PROXY="$HTTPS_PROXY" \
cargo test --manifest-path packages/tofu-core-rs/Cargo.toml \
  --test live_search_cases -- --nocapture

# Pi (MCP server from the installed pi-web-access package)
TOFU_LIVE_PROXY="$HTTPS_PROXY" node ./run-pi-arm.mjs \
  ../../free-depth-cases.json ./pi-arm

# Paired report
node evaluations/search_quality/free-depth-compare.mjs \
  --manifest evaluations/search_quality/free-depth-cases.json \
  --arm tofu-free=tofu-free.results.jsonl \
  --arm pi=pi.results.jsonl \
  --out paired
```
