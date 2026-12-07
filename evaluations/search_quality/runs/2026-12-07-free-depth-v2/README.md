# 2026-12-07 free-depth v2 (parallel content lane)

> Superseded by `../2026-12-08-free-depth-v2/`. The race improved the mean but
> lost evidence quality (EU 3/8 coverage, WHO/SEC authority hints), so it was
> reverted in favor of a coverage-driven content supplement plus an exact
> archive preflight.

Manifest: `free-depth-cases-v2` (`../../free-depth-cases-v2.json`, frozen
2026-12-07). Twelve cases: the six v1 questions plus RFC 9110, Python 3.13
free-threading, WHO malaria, Japanese NTA filing, the German Grundgesetz, and
SEC Rule 10b-5. The live harness now loads the manifest directly
(`TOFU_LIVE_MANIFEST`); widening coverage no longer edits Rust case tables.

## Change

The managed search starts **free discovery and the keyless Exa MCP content
lane together**. Free results win when they already contain content; a slow
free wave no longer holds a result the content lane can already deliver. If
the content lane wins, the free wave is cancelled. Either way the evidence
pipeline receives the same `EvidencePage` contract, applies the shared
`coverage_complete` stop, and keeps the provider label (`Exa MCP`, `Bing`,
`Wikipedia`, ...). A rate-limited content lane is ignored and the free result
is used.

This replaced the sequential order (free wave, then Exa only if a row lacked
text). The measured progression on the same kind of cohort:

- sequential fallback: 9.7 s mean;
- shared coverage early-stop: 4.7 s mean;
- parallel free/content lane: 3.0 s mean.

## Observed

`paired.md` is the v2 comparator; `v1-subset.md` is the same Tofu run scored
against the frozen v1 manifest. Both arms returned 24/24 literal facts, 0
errors, $0.

| Case | Facts | Authority | Tofu ms | Pi ms |
|---|---|---:|---:|---:|
| WCAG 2.5.8 | 2/2 | 1/1 | 2,098 | 2,410 |
| PostgreSQL | 2/2 | 1/1 | 1,458 | 2,962 |
| BOE Ley 39/2015 | 2/2 | 1/1 | 1,708 | 2,315 |
| HKO typhoon | 2/2 | 1/1 | 1,514 | 2,635 |
| EU Data Act | 2/2 | 1/1 | 10,098 | 2,059 |
| Databricks | 2/2 | 1/1 | 1,501 | 5,443 |
| RFC 9110 | 2/2 | 1/1 | 1,416 | 2,270 |
| Python 3.13 | 2/2 | 1/1 | 3,573 | 2,738 |
| WHO malaria | 2/2 | 0/1 | 8,741 | 2,340 |
| NTA Japan | 2/2 | 1/1 | 1,387 | 1,953 |
| Grundgesetz Art. 1 | 2/2 | 1/1 | 1,362 | 3,498 |
| SEC Rule 10b-5 | 2/2 | 0/1 | 1,348 | 1,881 |

Tofu mean **3,017 ms**, Pi mean **2,709 ms**. On the v1 subset Tofu is
**3,063 ms** versus Pi **2,714 ms**; both 12/12 facts and 6/6 authority hosts.

Nine of twelve cases are at or below Pi's time. The two slow outliers (EU Data
Act and WHO malaria) are the free-tier limit showing: when the content lane is
rate-limited, the self-hosted free wave and official chain remain in control.
WHO and SEC also lose the authority-host hint when the content lane wins; the
literal facts are still present. `authority_hosts` is a discovery hint, not
document credit.

## Limits

Literal substring presence is not semantic entailment, answer correctness or
citation support. Coverage is lexical facet coverage. The Exa MCP free tier is
a hosted, rate-limited dependency; the self-hosted path remains the fallback.
One run under one proxy is not availability or quality evidence.

## Reproduce

```sh
TOFU_LIVE_SEARCH=1 \
TOFU_LIVE_MANIFEST="$PWD/evaluations/search_quality/free-depth-cases-v2.json" \
TOFU_MCP_HOST_BIN=/path/to/tofu-mcp-host \
TOFU_LIVE_PROXY="$HTTPS_PROXY" \
cargo test --manifest-path packages/tofu-core-rs/Cargo.toml \
  --test live_search_cases -- --nocapture

TOFU_LIVE_PROXY="$HTTPS_PROXY" node ./run-pi-arm.mjs \
  ../../free-depth-cases-v2.json ./pi-arm
```
