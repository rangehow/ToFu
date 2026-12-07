# 2026-12-07 free-depth paired run (Exa fallback)

Manifest: `free-depth-cases-v1` (`../../free-depth-cases.json`, frozen
2026-12-06). Six cases, two literal facts and one authority host each. This is
a delivery record, not a leaderboard.

## Arms

**tofu-free.** `tofu-mcp-host` built from the `feat/exa-mwmbl-fallback`
worktree, `depth=deep`, `max_chars=18000`, 25 s source-read config, one
long-lived host for all six cases, the operator's HTTP proxy. The managed
search now (a) retries a keyless engine through the ordinary HTTP client when
the shared route authority has no route (Mwmbl returned `RoutesExhausted`), and
(b) uses a keyless Exa MCP fallback only when no self-hosted engine produced an
established row. `tofu-free.results.jsonl` is the harness output; `output` is
the evidence dossier the model would see, `elapsed_ms` is the whole
`web_search` call.

**pi.** Pi Coding Agent 1.8.0 with `pi-web-access` 0.48.0, Node 22.23.5, no API
keys, default `auto` provider chain; Exa MCP answered every case. The arm called
the package's MCP server `web_search` once per case with `numResults=6`,
`includeContent=true`, the same HTTP proxy, and no model or curator call. Each
case used a fresh MCP process; `elapsed_ms` covers the tool call, not process
startup. `pi.results.jsonl` stores the text content the package returned.

## Observed

`paired.md` and `paired.json` are the comparator output. Both arms returned
12/12 literal facts, 0 errors and declared search cost $0. Tofu's mean was
9,748 ms; Pi's was 2,714 ms. WCAG 2.5.8 is now 2/2 with 8 sources and 10/10
coverage: the managed search reached Mwmbl through the direct-client fallback
and the dossier read the W3C and supporting pages. HKO remains 2/2 with 6
sources and 15/19 coverage at 9.2 s.

The speed gap is structural, not a missing page. Pi's Exa MCP returns search
rows with extracted content in one hosted call; Tofu spends most of its time
reading several self-hosted result pages to keep exact passages and coverage.
The Exa fallback improves accuracy when the free engines fail, but it is not the
primary lane, so it does not make the successful cases as fast as Pi.

## Limits

Literal substring presence is not semantic entailment, answer correctness or
citation support. An authority host in the output is a discovery hint, not
document credit. The Pi arm depends on a hosted, proprietary index whose free
tier, rate limits, retention and availability can change; the Tofu fallback
uses the same free Exa MCP tier and can also be rate-limited. One run under one
proxy is not availability or quality evidence. Changing the manifest, budgets,
provider order or tool surface starts a new cohort.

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
