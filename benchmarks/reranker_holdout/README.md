# Local reranker holdout pilot (2026-11-27)

**Decision: do not wire.** The quality gate passes numerically, but the
deployability gate fails on this host (p95 152.3 s against the 30 s scorer
allowance; every call would fall back to BM25), and the quality result is
saturated in a way that is not credible as independent confirmation of the
prior +0.37 nDCG gain. This pilot makes no production change.

## 1. Prerequisite: the pinned artifact was absent and was downloaded once

Before this pilot, `Qwen/Qwen3-Reranker-0.6B` was not present in any checked
location: no `models--Qwen--Qwen3-Reranker-0.6B` under `~/.cache/huggingface`,
no `*qwen3*reranker*` under `data/` or `uploads/`. The pinned artifact was
downloaded from the public repository at the revision already recorded in
`lib/model_info/local_model_artifacts.json:12-20`:

| field | value |
|---|---|
| repository | `Qwen/Qwen3-Reranker-0.6B` |
| revision | `e61197ed45024b0ed8a2d74b80b4d909f1255473` |
| license | Apache-2.0 |
| files | 8 (`README.md`, `config.json`, `generation_config.json`, `merges.txt`, `model.safetensors`, `tokenizer.json`, `tokenizer_config.json`, `vocab.json`) |
| total bytes | 1,207,485,009 |
| SHA-256 | all eight match the pinned values; `model.safetensors` is `27cd75a405b9c1b46b59abfd88aaa209e6fed2a1972cde9b70e7659537c5e65b` |

This was the only external model/artifact fetch. No private data was sent to
any provider. The public MIRACL topics, qrels, BM25 run and corpus shards were
also fetched read-only for the benchmark itself (section 2); no private ToFu
query or document was used.

The qualified runtime was reproduced in a disposable venv: transformers
5.20.2 and torch 2.14.1+cpu, matching the versions recorded in
`docs/RESOURCE_CONTROL.md:626-640`. The host is an AMD EPYC 7402 with AVX2 only
(no AVX-512, no BF16) and its GPUs are currently unavailable (CUDA device
initialization fails).
That matters for the latency result.

## 2. Holdout: fresh pools, reused dev queries

The prior 64-pool manifest is not retained in this public history (checked
docs, tags, unreachable Git objects, old branches and caches). The prior
393-query comparison equals the complete Chinese MIRACL dev split: the dev
topics file has exactly 393 lines. The prior 64 "nonoverlapping validation
pools" are therefore inferred to be train-split pools; exact query-level
disjointness cannot be proven without that lost manifest.

This pilot uses Chinese MIRACL **dev** queries with **new candidate pools**
frozen before scoring:

* 64 queries selected by `sha256("tofu-reranker-holdout-2026-11-26" + NUL +
  query_id)` from the 333 dev queries with at least one retrieved
  qrels-positive.
* Every retrieved qrels-positive is included at grade 3.
* 19 negatives are drawn from BM25 ranks 21-1000 (not the exposed top-20
  pool), excluding that query's retrieved positives; selection is salted
  SHA-256 order, fill from ranks 1-20 only if needed. Pools are 20-29
  candidates.
* Labels are MIRACL human qrels: positive = 3; tracked qrels zero = 0;
  unjudged pool member = 0 (standard pooled-IR assumption).

Manifest: `benchmarks/reranker_holdout/manifest.json`, SHA-256
`e3cdbdd50360cc66d97b8ad46e94e0609f4bbe020a4ce565afe28ec52c2081fb` (64
queries, 1,356 candidates, 140 positives). The manifest and its sidecar hash
were written before either ranking arm ran.

| source | revision | license | bytes / hash |
|---|---|---|---|
| MIRACL topics + qrels (zh dev) | `5be20db9509754dadad47689368639fcec739c00` | Apache-2.0 | 111,043 B total; topics `5b284a9a…`, qrels `5546474d…` |
| MTEB MIRACL BM25 run (zh) | `6d1962c527217f8927fca80f890f14f36b2802af` | Apache-2.0 | 4,229,961 B gz; jsonl `70615b69…` |
| MIRACL corpus (zh) | `d921ec7e349ce0d28daf30b2da9da5ee698bef0d` | Apache-2.0 | 733,255,826 B across 10 shards; 1,338 candidate passages, extract SHA-256 `495cc36d…` |

**Limitation, stated up front:** the dev queries were exposed in the prior
393-query comparison. This is a fresh-**pool** holdout, not a fresh-**query**
holdout. The deep-negative construction also makes the pool easier than the
prior hard pool: BM25 nDCG@5 is 0.528 here versus 0.417 in the prior record.
Absolute numbers are therefore not comparable to the prior 0.788.

## 3. Results (64 queries, 4 concurrent workers, default threads, 1024 tokens, batch 8)

The reranker arm applies `rerank_by_scores` to the same admitted candidate
pool; it never adds, removes or upgrades a candidate's evidence class.

| metric | BM25 baseline | reranker (quality arm, 62 applied) | operational arm (30 s deadline) |
|---|---:|---:|---:|
| nDCG@5 (primary) | 0.5279 | **0.9914** | 0.5279 |
| MRR@5 | 0.5299 | **1.0000** | 0.5299 |
| Hit@1 | 23/64 (0.3594) | **62/62 (1.0000)** | 23/64 (0.3594) |
| FP top-3 (grade-0 in top 3) | 63/64 (0.9844) | 44/62 (0.7097) | 63/64 (0.9844) |
| FN (grade≥2 outside top-5) | 33/64 (0.5156) | 4/62 (0.0645) | 33/64 (0.5156) |
| Brier | n/a (BM25 is not a probability) | 0.0257 (1,310 pairs) | n/a |
| ECE, 10 equal-width bins | n/a | 0.0384 | n/a |
| p50 scoring latency | ~3 ms | 104.2 s | 104.2 s |
| p95 scoring latency | ~3 ms | **152.3 s** | 152.3 s |
| peak child RSS | n/a | 1.927 GB | 1.927 GB |
| fallback rate | n/a | 2/64 at the 180 s offline bound (3.1%) | **64/64 at the 30 s production deadline (100%)** |

Paired bootstrap over the 62 applied queries (10,000 resamples, seed
20261126): mean nDCG@5 delta **+0.4620**, 95% CI **[0.3707, 0.5503]**. There
were 46 wins, 16 ties and 0 losses. The two timeouts at the 180 s offline bound
were `中国女足有哪些成绩？` (24 candidates) and `唐朝魏博现是在哪一城市？` (22
candidates).

Calibration is highly polarized: of 132 positives the median score is 0.9978;
of 1,178 negatives the mean is 0.0451, p95 0.3346, and 3.3% exceed 0.5. The
model put the human-positive at rank 1 in **62 of 62** applied queries. That is
the signature of an easy/memorized benchmark, not a demonstrated general
reranking gain. The 0.6-0.7 bin has 9 pairs and a positive rate of 0.111, so
the score is not uniformly calibrated; it must not become a cutoff.

The existing synthetic benchmark remains saturated and was not used as a
holdout: 25 cases, hit@1 = 1.0, MRR = 1.0, nDCG = 1.0, fact recall = 1.0.

## 4. Predeclared decision

The predeclared rule in the manifest is applied unchanged:

| condition | result |
|---|---|
| nDCG@5 ≥ +0.03 | pass (+0.4620, quality arm) |
| paired bootstrap 95% CI excludes 0 | pass ([0.3707, 0.5503]) |
| MRR and Hit@1 do not decrease | pass (1.0000, 1.0000) |
| FP top-3 does not increase by >1 pp | pass (0.9844 → 0.7097) |
| p95 within the 30 s search deadline | **fail (152.3 s)** |

Two 180 s timeouts make quality coverage 62/64 (96.9%); they are counted as
production fallbacks. Coverage is a data-validity caveat, not an additional
threshold; the five predeclared conditions are evaluated as stated above.

**Verdict: do not adopt.** The deployability condition fails, and the quality
condition—although numerically satisfied—is saturated at a level that suggests
MIRACL exposure or memorization by Qwen3-Reranker. It does not independently
reproduce the prior 0.788 result on a harder pool. The free-web +3.0% signal
with 2/28 regressions remains the more relevant practical estimate.

Latency detail: every one of the 64 calls exceeded 30 s. With the qualified
stack, a sequential single-search probe on one 20-candidate pool took 36.2 s
at the production default (24 threads, one quarter of 96 logical CPUs) and
32.8 s at 48 threads; the host's lack of BF16 support is the structural cause. A GPU or BF16-capable
CPU host would need a fresh latency and quality measurement; it is not covered
by this result.

## 5. Wiring recommendation and rollback (not executed)

If a future pilot passes both gates, the call point is the existing
caller-owned seam, not a new default:

* `packages/tofu-search/tofu_search/search/ranking_phase.py:13-43`
  (`rank_search_candidates`); the scorer block is lines 19-40 and the lexical
  fallback is lines 38-43.
* `lib/search/search_bridge.py:246-260` (`bind_search_reranking`) installs the
  explicit request-scoped scorer.
* `packages/tofu-search/tofu_search/search/rerank.py:185` (`rerank_by_bm25`)
  and `:197` (`rerank_by_scores`).
* `packages/tofu-search/tofu_search/local_rerank.py:124` (`score`) and `:161`
  (`close`).

Rollback is structural: remove the `bind_search_reranking` scope and
`rank_search_candidates` calls `rerank_by_bm25` again. A `LocalRerankError` or
timeout already falls back to lexical ranking in `ranking_phase.py:38-43`.
`LocalReranker.close()` retires the disposable child process group. Do not add
a score cutoff, do not use the score for candidate admission or evidence-class
upgrades, and do not change the default search path.

## 6. Constraints observed

* No score cutoff and no new tunable threshold; the five conditions above were
  predeclared before scoring, and the manifest was hashed before either arm ran.
* No permission or authority semantics changed.
* No private ToFu data was sent to any provider; the only model fetch was the
  public Apache-2.0 artifact.
* No production enablement and no default change.

## 7. Reproduction commands

```bash
# artifact (public weights only; hashes checked against local_model_artifacts.json)
# base = https://huggingface.co/Qwen/Qwen3-Reranker-0.6B/resolve/e61197ed45024b0ed8a2d74b80b4d909f1255473
# for f in README.md config.json generation_config.json merges.txt model.safetensors \
#          tokenizer.json tokenizer_config.json vocab.json; do curl -sSL "$base/$f" -o "$f"; done

PYTHONPATH=$PWD .venv/bin/python3 benchmarks/reranker_holdout/build_manifest.py \
  --data-dir "$HOME/.cache/tofu-models/miracl-zh-dev" \
  --out-dir benchmarks/reranker_holdout

PYTHONPATH=$PWD .venv/bin/python3 benchmarks/reranker_holdout/run_eval.py \
  --manifest benchmarks/reranker_holdout/manifest.json \
  --manifest-sha256 benchmarks/reranker_holdout/manifest.sha256 \
  --passages "$HOME/.cache/tofu-models/miracl-zh-dev/passages.jsonl" \
  --corpus-receipt "$HOME/.cache/tofu-models/miracl-zh-dev/corpus_receipt.json" \
  --model-dir "$HOME/.cache/tofu-models/qwen3-reranker-0.6b" \
  --python-executable "$HOME/.cache/tofu-reranker-clean/bin/python" \
  --out benchmarks/reranker_holdout/results.json --workers 4
```

`results.json` is the raw per-query evidence (scores, orders, latency, RSS,
errors, calibration bins and the decision record); its SHA-256 is
`5ebf9a054715f8231141a7df7e73a822d288d6a9e4f16d06916d46679ebffef9`, and the
per-query block hashes to
`1a448c34e99029c633729201f4dfa7212578ad56a646fa020c85c5b47e1b39fa`. The
`manifest.json` SHA-256 is `e3cdbdd5…` (sidecar and `sha256sum` agree). Corpus
passages and model weights stay outside the repository under
`~/.cache/tofu-models/`.
