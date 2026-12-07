# Search quality diagnostic

The native holdout described in `source-probe.md` uses two versioned
`tofu-mcp-host` binaries with the same public queries and settings.
`native-holdout.json` freezes source identities and negative controls.
`native-holdout-model.json` keeps model prompts and adjudication separate.
Verify live discovery and evidence grounding separately. Preserve each
arm's raw receipts and report missing responses.

`contracts.py` owns default public questions, budgets, citation-host policies
and conservative evidence predicates, including the shared optional fetch-query
schema. Its `observed_sources` projection owns chronological URL discovery for
dispatch, retrieved coverage and quote grading. Raw and visible-wording quote
matches are distinct observations from those admitted pages; page links never grant evidence
before the linked page is itself successfully fetched. `runner.py` registers frozen task packs
and transports the native application API through the
existing HTTPRuntime; `worker.py` executes disposable free retrieval operations
and projects native related discovery within the shared result budget.
Read `README.md` for scope, invocation, cost interpretation and evidence limits.

Changing questions, predicates, adapters or budgets starts a new cohort.
Keep reference answers out of model prompts and equal tool schemas in both arms.
Never promote these diagnostic cohorts into a search leadership claim.

`live-depth-cases.md` describes the opt-in Rust live harness in
`packages/tofu-core-rs/tests/live_search_cases.rs`. It calls the resident
`web_search` at deep depth without a model and records exact tool receipts; it
is a delivery inspection, not a new cohort or a ranking score.

`free-depth-cases.json` freezes `free-depth-cases-v1`;
`free-depth-cases-v2.json` freezes the twelve-case broader cohort (v1 plus
RFC 9110, Python 3.13, WHO malaria, NTA Japan, Grundgesetz Art. 1 and SEC Rule
10b-5). The live harness loads either manifest through `TOFU_LIVE_MANIFEST`.
`free-depth-compare.mjs` reads one JSONL tool-output set per arm and reports
literal facts, authority-host hints, latency, errors and declared cost;
`free-depth-compare.md` defines the arm contract and limits. It never invokes a
provider or model, and its output is not a leaderboard.

`source_corpus.py` pins external source annotations; `source_probe.py` reuses
the disposable workers for a separate model-free coverage probe. Read
`source-probe.md`; reference-URL hits are not answer or relevance grades.
Verify `tests/evaluations/test_search_source_probe.py` for this entry point.

Verify `tests/evaluations/test_search_quality.py`,
`tests/evaluations/test_search_quote_projection.py`,
`tests/evaluations/test_search_focused_reads.py`,
`tests/evaluations/test_search_observed_navigation.py`,
`tests/evaluations/test_search_terminal_errors.py`,
`tests/evaluations/test_search_candidate_projection.py` and the native HTTP tests in
`tests/evaluations/test_programmatic_pilot.py`; the default CLI is offline.
