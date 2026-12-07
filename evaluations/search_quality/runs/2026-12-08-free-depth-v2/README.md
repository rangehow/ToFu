# 2026-12-08 free-depth v2 (coverage-driven content)

Manifest: `free-depth-cases-v2` (`../../free-depth-cases-v2.json`, frozen
2026-12-07). Twelve cases: the six v1 questions plus RFC 9110, Python 3.13
free-threading, WHO malaria, Japanese NTA filing, German Grundgesetz Art. 1,
and SEC Rule 10b-5. The live harness loads the manifest through
`TOFU_LIVE_MANIFEST`.

## Change

The first broad run used a free/Exa **race**. It was faster on average but lost
evidence quality: EU Data Act returned 3/8 coverage and WHO/SEC lost their
authority-host hints, because the content lane cancelled discovery before the
official sources were read. That race was reverted.

The current design is coverage-driven:

- Free discovery runs first.
- Keyless Exa MCP `web_search_exa` is used only when the free rows' **content**
  does not already cover every query facet. Coverage is the same
  `evidence::coverage_complete` contract as the resident reader.
- If Exa is rate-limited, the self-hosted path remains.
- Before any network call, `web_search` checks the owner-scoped evidence
  archive. If prior pages already cover every facet, it returns the exact
  archived dossier immediately (source labels retained).
- Candidate reads still stop as soon as coverage is complete; official routing
  remains an enrichment beside readable candidates.

## Observed

`paired.md` is the v2 comparator; `v1-subset.md` scores the same Tofu run on the
frozen v1 manifest. Both arms returned 24/24 literal facts, 0 errors, $0.

| Case | Facts | Authority | Coverage | Tofu ms | Pi ms |
|---|---|---:|---|---:|---:|
| WCAG 2.5.8 | 2/2 | 1/1 | 9/10 | 6,770 | 2,410 |
| PostgreSQL | 2/2 | 1/1 | 9/9 | 4,056 | 2,962 |
| BOE Ley 39/2015 | 2/2 | 1/1 | 8/9 | 4,730 | 2,315 |
| HKO typhoon | 2/2 | 1/1 | 17/19 | 3,409 | 2,635 |
| EU Data Act | 2/2 | 1/1 | 8/8 | 2,422 | 2,059 |
| Databricks | 2/2 | 1/1 | 6/6 | 2,434 | 5,443 |
| RFC 9110 | 2/2 | 1/1 | 7/7 | 2,971 | 2,270 |
| Python 3.13 | 2/2 | 1/1 | 9/9 | 2,866 | 2,738 |
| WHO malaria | 2/2 | 1/1 | 8/8 | 3,082 | 2,340 |
| NTA Japan | 2/2 | 1/1 | 16/16 | 3,353 | 1,953 |
| Grundgesetz Art. 1 | 2/2 | 1/1 | 7/7 | 2,414 | 3,498 |
| SEC Rule 10b-5 | 2/2 | 1/1 | 7/7 | 2,154 | 1,881 |

Tofu mean **3,388 ms**, Pi mean **2,709 ms**. Tofu keeps **12/12 authority
hosts** (Pi 11/12), and every case has exact facet coverage of at least 7/10.
The v1 subset is 12/12 facts, 6/6 authority hosts, 3,970 ms versus Pi 2,714 ms.
EU is now 8/8 at 2.4 s. WCAG is the remaining slow case at 6.8 s (9/10); the
missing facet is generic, and the dossier reports it rather than inventing it.

## Repeat cache

`TOFU_LIVE_REPEAT=1` runs a case twice against the same owner archive. With
coverage already complete:

- EU Data Act: first 6,344 ms, repeat **466 ms** (8/8 coverage).
- PostgreSQL: first 6,733 ms, repeat **46 ms** (9/9 coverage).

The repeat path is exact archive reuse, labelled `Source: archive (...)`; a
query with any uncovered facet falls through to discovery.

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

# Repeat-cache pass
TOFU_LIVE_REPEAT=1 ... # same command, same archive roots

TOFU_LIVE_PROXY="$HTTPS_PROXY" node ./run-pi-arm.mjs \
  ../../free-depth-cases-v2.json ./pi-arm
```
