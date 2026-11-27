# Decision models: what the name covers, what ToFu can use now, and the one pilot worth running

**Status:** decision record / research evaluation, 2026-11-26.
**Scope:** read-only research. No product code changed. No credential printed. No private data sent to a new provider.
**Owner question:** “最近有种模型叫 decision model，本质上是大模型分类器吧，挺火的，我们项目要不要适配一下？看看对什么地方的运用有帮助。”

## 0. Bottom line (plain language)

1. **The concrete product is real, and it is not a chat model.** Alibaba's `decision-model` / `decision-model-preview` is a purpose-built discriminative classifier behind `POST /compatible-mode/v1/systemone`: one forward pass, no text generation, up to 16 typed questions (`choice` / `noul` / `score`), full probability distributions, $0.042 per 1M input tokens. [Documented]
2. **“本质是大模型分类器” is half right.** It is a classifier, but not a *large generative* classifier; and the category also contains rerankers, reward models/verifiers and routers, which output scores or actions rather than business classes. §1.7 states exactly where the shorthand misleads.
3. **ToFu is not ready to call it, and should not pretend it is.** There is no `/systemone` client, no `decision` capability kind, and no execution service. The model appears in our authority only as a non-callable draft (`identity_state=pending_identity`, `enabled=false`) with inherited `text` / 32,768-token facts that are wrong for it. [Verified]
4. **Our current credential cannot settle the question anyway.** The Bailian Token Plan row is present, but the plan reports its quota exhausted with a reset at 2026-12-24 16:00 UTC; the only evidence is a `429 insufficient_quota` on the chat path, and `/systemone` was never probed on the plan host. Sending private ToFu data to it is forbidden by this task's constraints. [Verified evidence file; endpoint availability unverified]
5. **The decision-shaped capability ToFu already owns is a local reranker, and it is unwired.** `Qwen3-Reranker-0.6B` is pinned in `lib/model_info/local_model_artifacts.json:12-20`, implemented in `packages/tofu-search/tofu_search/local_rerank.py:55`, exposed through `lib/search/search_bridge.py:246-260`, and **has no production caller**. The repo already recorded large gains on judged pools: nDCG@5 0.417 → 0.788, MRR 0.467 → 0.804, Hit@1 17/64 → 44/64. [Recorded]
6. **Highest-leverage recommendation:** do not integrate the vendor endpoint now; run the one offline pilot in §5 on the local reranker, and only then wire it into search ranking as an explicit opt-in. §6 explains why this beats the alternatives.

The rest of this document is the evidence behind those six sentences.

### 0.1 Evidence labels

| Label | Meaning |
|---|---|
| **Verified** | Reproduced here by a command, a code read, or a read-only storage query. Command/output in Appendix B. |
| **Documented** | Official vendor documentation or a peer-reviewed paper; not tested against a live account here. |
| **Recorded** | A measurement already written into the repository by an earlier qualified run; not reproduced in this session. |
| **Estimated** | Arithmetic or judgment; explicitly not measured. |

## 1. What “decision model” actually refers to

The phrase has no single definition. In the current context it most plausibly means the Alibaba product, but the same words are used for five other things. They have different output spaces and different risks, so the adaptation question must be answered per category.

### 1.1 The concrete product: Alibaba `decision-model` / `decision-model-preview`

**Protocol:** `POST /compatible-mode/v1/systemone` on a workspace gateway such as `https://{WorkspaceId}.cn-beijing.maas.aliyuncs.com/compatible-mode/v1/systemone`. [Documented — Alibaba Cloud Model Studio, “Decision Model API”]

**What one request carries:** a business `state` (string, object, or array; objects are serialized) plus a map of up to 16 questions. Each question is one of:

- `choice`: a map of option name → description, up to 255 options; returns `choice`, `confidence`, and `probabilities`.
- `noul` (“no/yes”): returns `noul`, i.e. P(yes) in [0, 1].
- `score`: an ordinal list of 2–255 levels (3–7 recommended); returns a probability-weighted `score` (can fall between levels), `confidence`, `legend`, and `probabilities`.

**What it returns:** the answer map, `usage.input_tokens`, and `latency_ms`. It does **not** generate text. The official page states: “returns classification, scoring, and yes/no decisions with full probability distributions and confidence in a single forward pass, without generating text.” [Documented]

**Limits and price (stable `decision-model`):**

| Fact | Value |
|---|---|
| Context window | 268,288 tokens (preview: 65,536) |
| Max output | — (no generated text) |
| Questions per request | 16 |
| Choice options | ≤ 255 |
| Score levels | 2–255 (3–7 recommended) |
| Input modality | Text, image (stable model; at most 4 images per question, 16 per request) |
| Function calling / structured outputs / web search / prefix completion / context caching / batch / fine-tuning | All **unsupported** |
| Price | $0.042 per 1M input tokens; no output-token price |
| Rate limits | 5,000 RPM; 5,000,000 TPM |

[Demonstrated — `decision-model-api` and `decision-model-stable` pages]

**Why this is a discriminative classifier, not a chat model:** there is no output text, no tool loop, and no `response_format`; the model's entire output is a fixed decision schema. The cost and latency are independent of output length because there is no output length.

**Our own encounter with it:** the Bailian Token Plan discovery created a pending offering for `decision-model-preview`, and the 2026-11-26 quota probe records a `POST …/chat/completions` with `decision-model-preview` returning `429 insufficient_quota` (“quota will reset at 12-24 16:00:00 UTC”). The `/systemone` path itself was not probed. [Verified — `docs/evidence/subscription-quota-20261125/README.md:36`; authority query in Appendix B]

### 1.2 LLM-as-judge / classifier via prompt

A general chat model is asked to emit a label (or a JSON object) and often a rationale. Zheng et al. evaluate this pattern on MT-Bench and Chatbot Arena: strong LLM judges can reach over 80% agreement with human preferences, but the paper documents position, verbosity and self-enhancement biases plus limited reasoning. [Documented — arXiv:2306.05685]

**Output space:** a label plus prose. It is usually parsed from text; there is no probability distribution, and the model's stated confidence is not a calibrated probability.

**Where ToFu already uses it:** the approval delegate (`lib/tasks_pkg/approval_delegate.py:6-18`) runs a bounded, tool-less adjudicator child against a natural-language policy. An “approve” only mints a single-use receipt; undecided, malformed or timed-out adjudication falls through to the human gate. This is the correct shape for a model in a safety path: advice, never authority.

### 1.3 A genuinely small discriminative classifier (fine-tuned encoder)

Encoder-only transformers remain the workhorse for classification and retrieval. ModernBERT (arXiv:2412.13663) is a recent example: an encoder-only model trained for classification and retrieval, positioned as a Pareto improvement over older BERT-family encoders. [Documented — arXiv:2412.13663]

**Output space:** a class distribution from a task-specific head, trained on labelled data. The model is small and cheap, but it only knows the labels it was trained on; it cannot follow a new instruction at inference time.

### 1.4 Reranker

A reranker takes a query and a candidate document and produces a relevance score used to reorder a fixed candidate set. Qwen3-Reranker is a cross-encoder built on Qwen3; the official Qwen blog describes the reranking models as cross-encoder architectures and reports MTEB-R/CMTEB-R/MMTEB-R results. The widely used scoring recipe reads the `yes` and `no` token logits at the last position and uses P(yes) as the score. [Documented — Qwen blog, “Qwen3 Embedding”; vLLM Qwen3-Reranker example; Hugging Face discussion]

**Output space:** a scalar relevance score per (query, document). It is not a business class, it is not comparable across queries, and it is not automatically a calibrated probability; ordering is only meaningful within a candidate set. The candidate set still has to come from recall; a reranker cannot recover evidence that was never retrieved. ToFu's own quality doc states this explicitly: “Pure reranking also leaves a pool containing only question-repeating promotional pages without an answer.” [Recorded — `packages/tofu-search/docs/relevance-quality.md:662-666`]

### 1.5 Reward model / verifier

A reward model is trained on human comparisons/rankings to predict which output a human would prefer; InstructGPT uses such a model as the reward signal for RLHF. [Documented — arXiv:2203.02155] A verifier is trained to judge correctness, often per reasoning step; “Let's Verify Step by Step” trains a process-supervised reward model on 800k step-level human labels and shows it outperforms outcome supervision on MATH. [Documented — arXiv:2305.20050]

**Output space:** a scalar preference or a step-correctness score. It is a training or selection signal, not a category, and not a runtime authority. A verifier can say “this step looks wrong”; it cannot authorize an action.

### 1.6 Routing model

A routing model chooses which model or path should handle a request. RouteLLM trains routers on human preference data to choose between a strong and a weak model, reporting over 2× cost reduction in some settings without quality loss. [Documented — arXiv:2406.18665; github.com/lm-sys/RouteLLM] The router's output is a win probability or a policy action; a threshold turns it into a route. The output space is an action, not a class.

### 1.7 “Essentially an LLM classifier”: what is right and what is incomplete

**Right:**

- The Alibaba decision model is a classifier: it returns a distribution over a caller-defined label set, and it does not generate text.
- LLM-as-judge is a generative model used as a classifier; its output is a label plus rationale.
- A reranker's Qwen3 scoring head is literally a yes/no classifier over a (query, document) pair.

**Incomplete, and this is the part that matters for adaptation:**

1. **“Large” is the wrong axis.** The decision model is purpose-built and input-only; cost and latency are independent of output length. A fine-tuned encoder is smaller still. Calling all of this “a large model classifier” hides the actual engineering choice: a task-specific discriminator can be much cheaper than a chat model.
2. **Reranker, reward model and verifier are scorers, not business classifiers.** Their numbers order candidates or predict preferences; they do not name a category, and a raw score is not a calibrated probability. A reranker's P(yes) is relative to its training distribution and to the query-document pair; ordering is only meaningful within a candidate set.
3. **A router's output is an action, not a class.** The decision is the threshold plus the policy (“if P(strong) > t, use the strong model”), and that policy is a product decision, not a model output.
4. **The model is not the decision.** Every use needs a deterministic decision rule: argmax, threshold, abstain, fallback. That rule is where false approvals, false deaths and false “done” verdicts live. Moving the rule into a probability does not remove the need for it; it hides it.
5. **A softmax/confidence is not calibration.** Before a number is used as a probability, measure Brier score / ECE on held-out data. The decision model's `confidence` is a model output, not a guarantee.
6. **The product's “Structured Outputs: Unsupported” is a warning.** It returns a fixed decision schema, not arbitrary JSON. It cannot replace `response_format` for general structured generation.

## 2. What ToFu can actually use now

### 2.1 Code-level capability matrix

| Capability | ToFu status | Evidence | Usable today? |
|---|---|---|---|
| Classification via a chat prompt | Ordinary chat call; no constrained decoding, no logprobs | `lib/llm/body/_build.py` builds a normal chat body; `lib/tasks_pkg/model_config.py:127` reads `responseFormat` | Yes, uncalibrated |
| JSON-schema structured output | `response_format` is forwarded to the provider; Responses maps it to `text.format`; Anthropic-shaped routes accept only `json_schema` (mapped to `output_config.format`) and refuse `json_object` or extra fields; no internal caller sets it and no post-validation | `lib/llm/body/_build.py:178-180`; `lib/llm/responses_outbound/_to_responses.py:214-233`; `lib/llm/anthropic_outbound/_to_anthropic.py:546-557`; `lib/compat/openai.py:67-68` | Partially: protocol-dependent, unverified |
| logprobs / top_logprobs | Not exposed as a request field; only listed as a repairable parameter to strip when a provider rejects it | `lib/llm/request_repair.py:82-83` is the only `logprob` reference in `lib/` | No |
| Remote rerank endpoint | The capability taxonomy declares `endpoint: rerank`, but there is no rerank execution service; only embeddings have one (`embedding_execution.py`) | `lib/model_info/capability_taxonomy.py:109-110`; `lib/model_routing/embedding_execution.py:1` | No |
| Local reranker | Implemented and bound; pinned artifact installed and run offline for the 2026-11-27 pilot; no production caller | `packages/tofu-search/tofu_search/local_rerank.py:55`; `lib/search/search_bridge.py:246-260`; pilot: `benchmarks/reranker_holdout/README.md` | Not wired; p95 152 s > 30 s and quality saturated (§5.9) |
| Decision `/systemone` | No client, no `decision` capability kind, no execution service; the discovered offering is a non-callable draft | `lib/model_info/catalog_supply.py:40,45`; no `'decision'` in `lib/model_info/capability_taxonomy.py`; authority query below | No |
| LLM-as-judge | Approval adjudicator is implemented and fail-closed | `lib/tasks_pkg/approval_delegate.py:6-18,226,297` | Yes, advisory only |

### 2.2 Current provider/account inventory (read-only)

The live model-routing authority (`storage_model_routing_authorities`, one row) was read in SQLite read-only mode. Secret/credential/token/key fields were skipped by the inspection script; no value was printed. [Verified]

| Fact | Value |
|---|---|
| Providers | 4: `auto_vllm_8000`, `bailian_token_plan`, `oauth_codex`, `opencode_go` |
| Offerings / Models / Deployments / Credentials | 62 / 105 / 62 / 6 |
| Capabilities actually in use | `text`, `vision`, `thinking`, `cheap`, `audio_gen`, `image_gen`, `video`, `video_gen`, `transcription`, `tts` |
| `reranking` capability in use | No |
| `decision` capability in use | No |
| `logprob` / `structured` capability in use | No |
| Bailian plan connection base URL | `https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1` |
| `decision-model-preview` offering | `identity_state=pending_identity`, `enabled=false`, `capabilities=["text"]` (inherited), `context_window=32768` (inherited), no Model row |
| Plan quota for that model | Exhausted; reset 2026-12-24 16:00 UTC (from the 2026-11-26 evidence file) |

This is the strongest single piece of evidence for the “do not adapt yet” answer: **the admission boundary already did the right thing.** It left the model as a non-callable draft because official facts were missing, and the discovery vocabulary treats a `/v1/systemone` row as non-chat (`lib/model_info/catalog_supply.py:40,45`; `lib/llm_dispatch/discovery/_discover.py:140-157`). The inherited `text` / 32,768 values are exactly the kind of guess the boundary refuses to promote. Bypassing that boundary to “just try it” would call a 268k-context discriminative model with the wrong protocol and the wrong facts.

### 2.3 Documented vs. usable

| Claim | Documented? | Usable in this account/endpoint now? | Verdict |
|---|---|---|---|
| `decision-model` returns calibrated-looking class probabilities | Yes (official API page) | Not callable: no client; plan quota exhausted; `/systemone` not probed on the plan host | **Documented, not usable** |
| `decision-model` supports arbitrary structured output / JSON schema | No — the model page says “Structured Outputs: Unsupported” | n/a | **False; do not design around it** |
| Chat models support `logprobs` | Provider-dependent, documented by some vendors | ToFu does not send or parse them | **Not a ToFu capability** |
| Chat models support `response_format` / JSON schema | Provider-dependent | ToFu forwards it; no internal caller; no live provider test here | **Plumbed, unverified** |
| Remote rerank endpoint | Taxonomy declares it | No executor | **Not a ToFu capability** |
| Local Qwen3-Reranker works | Yes (pinned artifact + local worker) | Artifact hash-verified for the 2026-11-27 pilot; host binding has no production caller; p95 152 s, quality saturated | **Implemented, not wired** |
| LLM-as-judge approval | Yes (bounded adjudicator) | Yes, but quality/calibration unmeasured | **Advisory only** |

## 3. Ranked candidate uses in ToFu

Ranking rule: daily impact × leverage ÷ regression risk. A candidate is only considered where there is a **candidate set** or a **decision with labels**; otherwise a probability model has nothing to learn from and no way to be falsified.

| Rank | Use | Current owner | If changed to a probability model | Main risk | Falsifiable metric |
|---|---|---|---|---|---|
| 1 | Search result reranking | `ranking_phase.py:12-43` (BM25 fallback) | Semantic ordering of an existing candidate set | Over-trusting a score; CPU cost; small free-web gain | nDCG@5 / MRR / Hit@1 on a fresh judged holdout |
| 2 | Duplicate delegation detection | No semantic detector; identity index only (`segmented.py:56`); prompt guidance (`coordinator.py:57-59`) | Flag “this looks like an open delegation” before spending | False positive blocks legitimate rework | Precision/recall on labelled historical pairs; FP cost |
| 3 | Tool discovery reranking | `gateway.py:2194,2411-2445`; `mcp/tool_search.py:1-12` | Better top-k tool ordering in a large MCP catalog | Wrong tool hidden; short keyword-rich descriptions may not benefit | Top-1/top-3 recall on synthetic query→tool set; turns-to-correct-tool |
| 4 | Task-board staleness annotation | Board statuses are Coordinator-declared (`coordinator.py:175-192`); due commitments are deterministic (`coordinator_commitments.py:1-20`); no stale classifier | Flag rows whose claimed progress has no evidence | Owner-facing truth; false stale erodes trust | Precision of stale flags vs owner/lead adjudication |
| 5 | Memory prefetch reranking | Local high-confidence selection; former cheap-LLM reranker removed (`_memory_prefetch.py:1-8`) | Better memory recall | Context pollution; latency; no labels | Prefetch precision; answer quality with/without |
| 6 | Model routing | Deterministic score tuple (`candidate_compiler.py:543-558`); quality-ranked degradation (`292-296`) | Learned cost/quality router (RouteLLM-style) | Overrides owner pins/authorization; silent quality downgrade | Cost per successful turn at matched quality; % pinned turns must stay 100% |
| 7 | Compaction trigger | 0.90 of usable context (`_tokens.py:814`; `_constants.py:85`); route window is the hard boundary | “Compact when information density is low” | Lossy summaries; cache invalidation; a learned trigger is a new hyperparameter | Post-compaction task success at fixed budget; summary loss |

### 3.1 Rank 1 — search result reranking (the only one with an existing implementation and measured gain)

**Current:** `rank_search_candidates` (`packages/tofu-search/tofu_search/search/ranking_phase.py:12-43`) uses a caller-supplied local scorer if one is bound, otherwise `rerank_by_bm25` (`search/rerank.py:185`); `rerank_by_scores` (`:197`) applies the neural scores. The host binding exists at `lib/search/search_bridge.py:246-260`, but `rg bind_search_reranking` finds only the definition and its unit test — **no production caller**. [Verified]

**Why it matters:** search is the highest-frequency decision with a candidate set in the product. Every research turn, every `web_search`, and every knowledge-base query depends on ordering. The current default is lexical; the repo's own quality doc records that lexical matching misses semantic relations.

**Recorded evidence:**

- 393-query Chinese development comparison: 0.429 nDCG@5 → 0.794 (Qwen3-Reranker-0.6B) and 0.782 (BGE-reranker-v2-m3). These are previously exposed judged passage pools, not a retrieval holdout. [`relevance-quality.md:562-563`]
- 28-query free-web validation: discounted visible-metadata utility +3.0%; direct-information listings 84 → 86; 11 queries improved, 15 tied, 2 regressed. Labels were assistant relevance judgments, not independent human labels. [`relevance-quality.md:569-573`]
- 64 nonoverlapping Chinese MIRACL validation pools: nDCG@5 0.417 → 0.788, MRR 0.467 → 0.804, Hit@1 17/64 → 44/64; 47 nDCG wins, 9 ties, 8 losses. [`relevance-quality.md:613-614`]
- The doc explicitly says these pools “support optional execution, not changing the default or claiming broad superiority.” [`relevance-quality.md:617-620`]

**What a probability model would improve:** ordering of already-admitted candidates; not recall, not truth, not extraction. The doc's guard is explicit: “Neural probabilities must not make unrelated listings eligible for upstream rank priors: positivity is not lexical evidence or a calibrated truth threshold.” [`relevance-quality.md:580-584`]

**Risk:** the model is not installed by default; CPU cost is real (112.04s for 64 body pools across four calls; median 6.65s; peak RSS 2.08 GiB — `docs/RESOURCE_CONTROL.md:638-640`); the free-web gain is small and two queries regressed; the score is not calibrated; a reranker cannot recover a missing source.

**Falsifiable metric:** nDCG@5 on a **fresh, predeclared, nonoverlapping** judged holdout, baseline BM25 vs candidate, paired bootstrap 95% CI; secondary MRR/Hit@1; false-positive top-3 rate; p95 latency. Adopt only if the CI excludes zero and the false-positive rate does not materially increase. This is the pilot in §5.

### 3.2 Rank 2 — duplicate delegation detection

**Current:** there is no semantic duplicate detector. `lib/project_dispatch/segmented.py:56` only rejects a duplicate *identity* in the dispatch assignment index. The Coordinator prompt asks the lead to “prefer follow_up to a new Worker for the same goal” and to use `review decision=rework` when the same Worker should fix its result (`lib/tools/coordinator.py:57-59`), but that is prompt guidance, not a check. The board forbids two open commitments with the same title (`lib/conversations/coordinator_commitments.py:1-12`), which is a post-hoc title rule, not intent similarity. The integration radar (`lib/project_mod/integration_radar.py:1-12`) detects overlapping *files*, not duplicate requests. [Verified]

**What it would improve:** a new delegation that repeats an open one wastes a Worker, money and owner attention. A classifier could flag it before dispatch.

**Risk:** false positives block legitimate work. Independent verification, a deliberate second opinion, and a rework after a changed premise all look similar to a duplicate. This must be an advisory badge, never a gate.

**Falsifiable metric:** precision/recall on a labelled set of historical delegation pairs (same goal vs. genuinely different), with the costs separated: a false positive costs a blocked legitimate delegation; a false negative costs a duplicate Worker. Adopt only if precision is high enough that the lead would not ignore the badge.

**Verdict:** worth an offline labelling experiment; not first.

### 3.3 Rank 3 — tool discovery reranking

**Current:** `search_executable_catalog` (`lib/tools/gateway.py:2194`) scores tools with a BM25-like lexical model plus concept aliases (`:2411-2445`). MCP selection uses a bounded lexical index and freezes the wire for prefix-cache stability (`lib/mcp/tool_search.py:1-12`). [Verified]

**What it would improve:** in a large MCP catalog, the correct tool should appear in the first page. A cross-encoder could rank “what the model means” above literal token overlap.

**Risk:** tool names and descriptions are short and keyword-rich; a reranker may add little. Hiding the right tool is expensive (the model may re-search or use a wrong tool), and `tool_search` has a fail-open/exact-name path that must not be broken.

**Falsifiable metric:** top-1/top-3 recall on a synthetic query→tool set drawn from the real catalog, and turns-to-correct-tool in a replay. No production change until the lexical baseline is beaten on a held-out set.

**Verdict:** offline only; lower leverage than search.

### 3.4 Rank 4 — task-board staleness annotation

**Current:** board statuses are `pending` / `in_progress` / `completed` / `cancelled`, written by the Coordinator through `update_task_progress` (`lib/tools/coordinator.py:175-192`; status vocabulary at `lib/conversations/coordinator_progress.py:72-76`). Due commitments are deterministic: a task carrying `due` is a promise, and the scheduler wakes on the earliest open due time (`lib/conversations/coordinator_commitments.py:1-20`). There is **no** stale classifier. `lib/project_mod/stale_residue.py:1-17` is about disposable Git residue, not board rows. [Verified]

**What it would improve:** the owner wants to know which rows are really stale. A model could flag “in_progress but no evidence event for N hours” or “claimed progress contradicts the last Worker state.”

**Risk:** the board is owner-facing truth. A false “stale” label is worse than no label. It must never auto-close, auto-reassign or change status.

**Falsifiable metric:** precision of stale flags against the owner/lead's adjudication, and the false-positive rate. Start with a deterministic evidence rule (last event time, Worker state, due time), not a model; add a model only to explain *why* a row looks stale.

**Verdict:** deterministic evidence first; a model is a later annotation.

### 3.5 Rank 5 — memory prefetch reranking

**Current:** the former background cheap-LLM reranker was removed for latency, billing, late-write races and a second context owner; the current path is a synchronous local high-confidence selection (`lib/tasks_pkg/orchestrator/_memory_prefetch.py:1-8`). [Verified]

**What it would improve:** better recall of relevant memories before the turn.

**Risk:** context pollution, latency, and no labels for “this memory helped.” The owner already has a memory system; adding a second ranking authority is a regression risk.

**Falsifiable metric:** prefetch precision and downstream answer quality with/without, at fixed context budget.

**Verdict:** low priority; the removal was deliberate.

### 3.6 Rank 6 — model routing (do not replace the deterministic policy)

**Current:** `_rank_candidates` (`lib/model_routing/candidate_compiler.py:324`) sorts by a tuple: preferred provider, offering priority, health penalty, cache affinity, connection priority, deployment priority, latency, price, provider/deployment/credential ids, quota rank, account default (`:543-558`). Quality-ranked degradation after a failure uses `quality_rank` (`:292-296`). Exact pins and grants are resolved by `selection_resolution.py:85-100`. [Verified]

**What a learned router could improve:** cost/quality trade-off, as RouteLLM shows. But ToFu has no preference data, and its routing authority is an explicit owner contract with pins, grants, quotas and prices. A model that silently overrides a pin would be an authorization change, not an optimization.

**Risk:** high. The owner's explicit model choice, the billing boundary and the capability contract are all encoded here. A probabilistic router would also be a new tuning surface (AGENTS.md design principle 5).

**Falsifiable metric:** cost per successful turn at matched quality, with the pinned-model share locked at 100% for pinned requests. If a future router cannot preserve that, it is not admissible.

**Verdict:** no. Keep the deterministic tuple. A model may, at most, *suggest* a cheaper model in the UI; it must not select a route.

### 3.7 Rank 7 — compaction trigger (do not replace the window-safety ceiling)

**Current:** force-compact fires when the complete prompt exceeds 90% of usable context (`lib/tasks_pkg/compaction/_tokens.py:814`; `_SUMMARY_TRIGGER_RATIO = 0.90` at `lib/tasks_pkg/compaction/_constants.py:85`). The comment records the 2026-04-19 decision to raise 0.80 → 0.90 to reduce compaction aggressiveness. The 0.90 is the force-compact **trigger**; the route window itself is the hard failure boundary, and a model must not move either. [Verified]

**What a probability model could improve:** compact earlier when information density is low and later when it is high, potentially saving cache misses and preserving detail.

**Risk:** summaries are lossy; compaction changes the prompt prefix and can invalidate provider cache; a learned trigger is a new hyperparameter, which the repo's design principles forbid unless an external contract defines it. Most importantly, a model must never be allowed to exceed the hard window ceiling.

**Falsifiable metric:** post-compaction task success at a fixed token budget, summary-loss rate, and cache-hit rate, against the current 0.90 policy. If the model cannot beat the deterministic policy on held-out long turns, it is not an optimization.

**Verdict:** do not replace the ceiling. At most, choose among already-safe compaction actions; never let a score decide whether the window is safe.

## 4. Hard red lines

These are not “high-risk” areas to be traded off. They are places where a probabilistic output may exist only as an **advisory annotation**, and the final decision must remain with a human or a deterministic rule. A model must not mint a receipt, change a status, close a task, approve a call, declare a death, or move money.

| Area | Current deterministic owner | Why a probability must not decide | The only allowed model role |
|---|---|---|---|
| Authorization / permission | `lib/tasks_pkg/tool_dispatch/_pipeline.py:1614` (`_approval_stops_tool_call`); `lib/tasks_pkg/approval_delegate.py:6-18` | A false approve is an unauthorized side effect; a false deny blocks legitimate work. The gate is fail-closed and a human/agent adjudicator only binds a single-use receipt. | A bounded adjudicator may **advise**; undecided/malformed/timeout falls through to the human gate. Never a second approval path. |
| Security gates | Same as above; browser/path/network checks in the pipeline | “Probably safe” is not a security property. | None. A model may explain a refusal; it may not clear one. |
| Owner decisions | `lib/tasks_pkg/human_gate_registry.py:86` (first-resolution-wins); owner's exact words are the authority | A model cannot infer consent, classify silence as approval, or decide what the owner meant. | A model may summarize the options or restate a question; the owner (or an explicitly delegated human) decides. |
| Reaper: alive vs. dead | `lib/tasks_pkg/liveness.py:81-123` (`judge` uses event and dispatch clocks plus published `explained_wait` markers); `lib/tasks_pkg/explained_wait.py:1-10` | A false “wedged” kills real work; a false “alive” hides a stuck task. The evidence is clocks and process state, not a guess. | None for the verdict. A model may draft an explanation for the UI, clearly labeled as a guess, and must not feed the reaper. |
| Contract / schema validation | `lib/project_dispatch/repository.py:215-219` (`Draft202012Validator`); `lib/project_dispatch/contract.py` | A schema violation is exact. A probabilistic “looks valid” admits malformed durable state. | None. A model may propose a repaired value; the validator decides. |
| Money / quota / budget | `lib/agent_core/execution_budget.py:60` (`ExecutionBudget`); cost owners under `lib/cost.py` | A wrong charge or a waived quota is a real financial/authorization event. | None. A model may estimate cost for display; the budget owner charges. |
| Model routing authority / pins | `lib/model_routing/candidate_compiler.py:324,543-558`; `selection_resolution.py:85-100` | A route change can cross a billing, capability, data-egress or owner-pin boundary. | A model may suggest a model in the UI; it must not select, fall back across, or override a pin. |
| Compaction window safety | `lib/tasks_pkg/compaction/_tokens.py:814`; `_constants.py:85` | Exceeding the window is a hard provider failure, not a preference. | A model may choose among safe compaction actions; it cannot move the ceiling. |
| Citation verification | `packages/tofu-search/tofu_search/verify/__init__.py:1-8` | The verifier is deliberately zero-LLM: only a concrete identifier that definitively fails to resolve is `suspicious`; a missing title hit is `unverifiable`, never “fake.” | None. A model may explain a verdict; it must not upgrade `unverifiable` to `verified`. |
| Delivery acceptance | `lib/project_dispatch/acceptance.py:1-10` | Acceptance is the lead/owner's judgement over immutable checks; a model cannot accept on their behalf. | A model may summarize evidence or draft a review; the lead/owner decides. |

**The pattern already in the repo:** `approval_delegate.py` is the reference implementation of a model in a red-line-adjacent path. It runs with no tools, one bounded round, a fresh context and a deadline; it can only talk; an approve binds a single-use receipt to the exact call; anything undecided falls through to the human gate. Any future use of a decision model near a red line must copy that shape, not invent a second gate.

## 5. The one executable shadow/offline pilot

**Pilot name:** offline shadow evaluation of the pinned local Qwen3-Reranker-0.6B against the current BM25 ranking on a fresh, predeclared judged search holdout.

**Why this pilot:** it is the only candidate with (a) an existing implementation, (b) an existing host binding, (c) recorded gains, (d) no new provider and no private-data egress, and (e) a rollback that is simply “do not bind the scorer.” It tests the decision-shaped capability the owner is asking about, without adapting the vendor endpoint.

### 5.1 Baseline and candidate

- **Baseline:** current `rerank_by_bm25` ordering (`packages/tofu-search/tofu_search/search/rerank.py:185`), as called by `rank_search_candidates` when no local scorer is bound (`search/ranking_phase.py:41-43`).
- **Candidate:** `LocalReranker.score()` (`packages/tofu-search/tofu_search/local_rerank.py:55`) with the pinned `qwen3-reranker-0.6b-bf16` artifact (`lib/model_info/local_model_artifacts.json:12-20`), applied through `rerank_by_scores` (`search/rerank.py:197`).
- **Guard:** the candidate only reorders candidates already admitted by recall/evidence. It never adds, removes, or upgrades a candidate's evidence class. The existing guard is documented at `relevance-quality.md:580-584`.

### 5.2 Labelled data

**Primary holdout:** a fresh, predeclared sample of Chinese MIRACL validation pools, disjoint from the 64 pools used in the prior study. The dataset is public; it is not vendored in this repo (verified: no MIRACL fixture under `packages/tofu-search/tests/fixtures`). Predeclare the query IDs and relevance grades, write them to a manifest, and record the manifest SHA-256 before running either arm.

**Secondary / regression:** the 28 frozen free-web queries from the prior study and the 25 synthetic cases in `benchmarks/search_relevance.py`. These are **not** a holdout — they have been exposed. Use them only to detect regressions, never to claim a gain.

**Labels:** human relevance grades are the gold standard. If only assistant judgements are available, label them as such and keep the claim narrow; the repo's prior work did exactly that (`relevance-quality.md:571-573`). Do not present assistant labels as human labels.

### 5.3 Metrics, including calibration and error costs

| Metric | Definition | Why |
|---|---|---|
| **nDCG@5** (primary) | Graded nDCG at 5, per query, averaged; baseline vs candidate | The ranking metric the prior study used; directly comparable |
| MRR / Hit@1 | Secondary ranking metrics | Catch a candidate that wins nDCG but loses the top result |
| **Brier score** | Mean squared error of `P(yes)` against binary relevance (grade ≥ 2) | Calibration: is the score a probability or just an ordering? |
| **ECE** | Expected calibration error over 10 bins | Same; report both, because Brier and ECE can disagree |
| **False-positive top-3 rate** | Fraction of queries with a grade-0 result in the top 3 | Cost: a wasted read/fetch and a misleading citation |
| **False-negative rate** | Fraction of queries with a grade-≥2 result pushed below rank 5 | Cost: a missed source; the tail is a wrong answer |
| p50 / p95 scoring latency | Per query, including process startup and retirement | Operational cost |
| Peak child RSS | Sampled by `LocalReranker` | Operational cost |
| Fallback rate | `LocalRerankError` / timeout / deadline → BM25 | Robustness |

**Error-cost rule:** report false positives and false negatives separately; do not collapse them into one dollar number without measured downstream costs. A false positive costs one wasted read; a false negative can cost the answer. The owner's task success is the tail, not the average.

### 5.4 Cost estimate (explicitly estimated)

- **Local scorer:** $0 in API spend. The recorded CPU cost is 112.04s for 64 body pools across four calls (median 6.65s per call), with peak child RSS 2.08 GiB (`docs/RESOURCE_CONTROL.md:638-640`). For 200 pools, a linear estimate is ~350s single-process; this is an **estimate**, not a measurement, and the host load will change it.
- **Vendor decision model as an alternative judge:** 64 pools × 20 candidates × ~1,024 tokens ≈ 1.31M input tokens; at $0.042 per 1M input tokens ≈ **$0.055** (estimate). The cost is small; the blockers are access and data governance, not price. This number is included only to show that “cost” is not the reason to reject the vendor model.
- **Annotation:** if human grades are required, the cost is reviewer time, not compute. If assistant grades are used, label them as such.

### 5.5 Threshold and decision rule (predeclare before running)

Adopt the candidate only if **all** of the following hold on the primary holdout:

1. nDCG@5 improves by at least **+0.03** over BM25, and the paired bootstrap 95% CI excludes 0.
2. MRR and Hit@1 do **not** decrease.
3. False-positive top-3 rate does **not** increase by more than **1 percentage point**.
4. p95 latency is within the existing search deadline; if it exceeds it, the search falls back to BM25 and the candidate is not adopted for that path.
5. The calibration report is published, even if the score is used only for ordering. If a score cutoff is ever proposed, it must be chosen on the same holdout and approved by the owner; **no arbitrary cutoff is added in this pilot.** These five conditions are an offline adoption criterion, not product knobs.

If the primary metric fails, the correct outcome is “leave search on BM25.” That is a successful pilot, not a failure.

### 5.6 Rollback

The pilot is offline; there is no production change. If the candidate is later wired:

- `bind_search_reranking` is an explicit caller-owned scope (`lib/search/search_bridge.py:246-260`); removing the binding restores BM25.
- `LocalReranker` owns a disposable process group; `close()` retires it. A scoring failure already falls back to lexical ranking (`ranking_phase.py:30-37`).
- There is no persistent feature flag and no default change in the pilot. The production decision is a separate, owner-visible step.

### 5.7 Prerequisites and non-goals

**Prerequisites:**

- The pinned artifact was **not found in the checked locations** on this host: `find` over `~/.cache`, `data`, and `uploads` (maxdepth 5) for `*qwen3*reranker*` returned nothing (Appendix B). The pilot requires a one-time download of the public Apache-2.0 artifact at revision `e61197ed45024b0ed8a2d74b80b4d909f1255473`, verified against the hashes in `local_model_artifacts.json`. This is an external fetch; do it only with the owner's approval, and never send private data.
- The scoring run must be offline: no sockets, no provider calls, no paid search. The prior qualification used the same constraint (`relevance-quality.md:617-620`).

**Non-goals:**

- No vendor `/systemone` call.
- No private ToFu queries sent to any provider.
- No change to the production default, no new persistent flag, no score cutoff.
- No claim about agent task success; this pilot measures ranking only.

### 5.8 Executable shape

The harness already exists in pieces:

1. **Manifest:** write `holdout.json` with query IDs, candidate passages, and graded labels; record its SHA-256. Keep it outside the repo if it is large; commit only the hash and the generator.
2. **Baseline run:** import `tofu_search.search.rerank.rerank_by_bm25` on each pool; write ordered URLs and per-query metrics. This is offline and needs no model.
3. **Candidate run:** instantiate `LocalReranker(model_dir, ...)`, call `score()` on `build_scoring_texts(query, candidates)` with the same 1,024-token scorer limit and batch-of-eight policy used by the prior qualification; apply `rerank_by_scores`; write the same report.
4. **Compare:** paired bootstrap over queries; Brier/ECE; false-positive/negative rates; latency/RSS.
5. **Record:** commit the report and the decision (adopt / stop) next to this document. If the artifact is missing, record “not run — prerequisite missing,” not a fabricated number.

The synthetic `benchmarks/search_relevance.py` is **not** the primary harness: we ran it and it is saturated (25 cases, hit@1 = 1.0, nDCG = 1.0; Appendix B). It is a regression probe, not a discriminator. This is exactly why the pilot needs a fresh judged holdout.

### 5.9 Pilot result (2026-11-27)

The offline pilot is recorded in `benchmarks/reranker_holdout/README.md`; raw per-query evidence is `benchmarks/reranker_holdout/results.json`, and the frozen holdout manifest SHA-256 is `e3cdbdd50360cc66d97b8ad46e94e0609f4bbe020a4ce565afe28ec52c2081fb`. It downloaded and hash-verified the public Apache-2.0 artifact (8 files, 1,207,485,009 bytes), used 64 Chinese MIRACL dev queries with new deep-negative pools frozen before scoring, and ran BM25 versus `rerank_by_scores` through the production functions.

- **Quality arm (62/64 applied):** nDCG@5 0.9914 vs 0.5279 BM25; MRR 1.0000 vs 0.5299; Hit@1 62/62 vs 23/64; FP top-3 0.710 vs 0.984; FN 0.065 vs 0.516; Brier 0.0257 and ECE 0.0384 on 1,310 pairs; paired bootstrap **+0.4620, 95% CI [0.3707, 0.5503]** (10,000 resamples, seed 20261126).
- **Deployability:** p50 104.2 s, p95 152.3 s, peak child RSS 1.927 GB. Every call exceeded the 30 s scorer allowance, so the production path would fall back to BM25 for 64/64 queries; two calls timed out at the 180 s offline bound. The host is an AVX2-only AMD EPYC 7402 (no BF16/AVX-512) with GPUs unavailable; 48 threads still took 32.8 s for one 20-candidate pool.
- **Why the quality number is not accepted as independent confirmation:** the model put the human positive at rank 1 in all 62 applied queries, the new pool is easier than the prior hard pool (BM25 0.528 vs 0.417), and Qwen3/MIRACL exposure is likely. The result saturates rather than reproducing the prior 0.788. The dev queries were also exposed in the earlier 393-query comparison; the prior 64-pool manifest was not retained, so exact query-level disjointness cannot be proven.
- **Verdict: do not wire.** The predeclared p95 condition fails and the quality condition, while numerically met, is not credible as a general gain. No score cutoff, no default change, no production enablement. Rollback (if ever wired) remains removing `bind_search_reranking`; the lexical fallback is `ranking_phase.py:38-43`.

## 6. The one highest-leverage recommendation

**Pilot outcome (2026-11-27): do not wire now.** The §5.9 run passed the ranking thresholds but failed the 30 s deployability gate and produced a saturated, likely memorized gain. The recommendation below is the design position for a future hardware/fresh-holdout retry, not an instruction to wire today.

**Wire the pinned local Qwen3-Reranker-0.6B into search ranking as an explicit, caller-owned opt-in — only after a future §5-style pilot confirms both the gain and the deadline on fresh data and capable hardware — and do not add a score cutoff.**

Why this one, and not the vendor endpoint:

- **It is the only decision-shaped capability with a working implementation and a measured gain.** The artifact is pinned, the local CPU worker exists, the host binding exists, and the repo recorded nDCG@5 0.417 → 0.788 / Hit@1 17/64 → 44/64 on 64 held-out pools. The vendor model has documentation and a quota error, not an implementation.
- **It has the highest daily impact of the candidates.** Search ordering touches every research turn; duplicate detection, tool discovery, board staleness and memory prefetch are narrower. Model routing and compaction are red-line or hyperparameter traps.
- **It adds no new provider and no private-data egress.** The model runs locally; the pilot is offline.
- **Its rollback is structural, not a flag.** The binding is a scope; removing it restores BM25. A scoring failure already falls back.
- **It is falsifiable.** nDCG@5/MRR/Hit@1 on a predeclared holdout, plus calibration and FP/FN costs. If it fails, we learn that too.

**Expected gain:** the recorded judged-pool gain is large (+0.37 nDCG@5), but the free-web gain is small (+3.0% utility, 2/28 regressions) and the labels are assistant-grade. Expect a real but modest improvement in source ordering, not a transformation of answer quality.

**Uncertainty:** the 2026-11-27 pilot installed and ran the artifact; the fresh-pool gain saturated (nDCG 0.991, MRR 1.0) and p95 was 152 s, so it did not confirm a deployable gain. The CPU cost is material and the reranker cannot fix recall. If a future fresh-query holdout fails, do not wire it, and do not substitute the vendor decision model — the correct next step would be a different candidate from §3, not a more expensive classifier.

## 7. What this evaluation did not verify

- **No live `/systemone` call.** The plan reports its quota exhausted with a reset at 2026-12-24 16:00 UTC, the plan host is `token-plan.cn-beijing.maas.aliyuncs.com` rather than a `{WorkspaceId}` gateway, and `/systemone` was never probed. The endpoint's availability on our credential is **unknown**, not “working.”
- **No live logprobs test.** ToFu does not expose the field; the claim is code-level.
- **No live JSON-schema enforcement test.** `response_format` is forwarded, but provider enforcement and post-validation are unverified.
- **Local reranker run (2026-11-27).** The pinned artifact was hash-verified and run offline; see §5.9. The quality gain saturated and the 30 s deadline failed, so it is not wired. The earlier repo-recorded 0.788 was not independently reproduced on a harder fresh-query pool.
- **No human labels / calibration measurement.** The pilot is designed to produce them.
- **No production impact.** No product code was changed.

## Appendix A — Primary sources

| Source | URL | Used for |
|---|---|---|
| Alibaba Cloud Model Studio, Decision Model API | https://www.alibabacloud.com/help/en/model-studio/decision-model-api | Protocol, request/response schema, limits, images, pricing/rate-limit link |
| Alibaba Cloud Model Studio, decision-model (stable) | https://www.alibabacloud.com/help/en/model-studio/decision-model-stable | 268,288 context, $0.042/M input, 5,000 RPM / 5,000,000 TPM, unsupported capabilities |
| QwenCloud, Decision model API reference | https://docs.qwencloud.com/api-reference/decision-model-api | Independent corroboration of `client.decision.create`, `decision-model` / `-preview` |
| Zheng et al., “Judging LLM-as-a-Judge with MT-Bench and Chatbot Arena” | https://arxiv.org/abs/2306.05685 | LLM-as-judge agreement and biases |
| Clavié et al., “Smarter, Better, Faster, Longer: A Modern Bidirectional Encoder…” | https://arxiv.org/abs/2412.13663 | Encoder-only classifiers/retrieval |
| Qwen, “Qwen3 Embedding” | https://qwenlm.github.io/blog/qwen3-embedding/ | Qwen3-Reranker cross-encoder, sizes, MTEB results |
| vLLM, Qwen3-Reranker example | https://docs.vllm.ai/en/v0.9.2/examples/offline_inference/qwen3_reranker.html | yes/no logits scoring recipe |
| Ouyang et al., “Training language models to follow instructions with human feedback” | https://arxiv.org/abs/2203.02155 | Reward model from human rankings |
| Lightman et al., “Let's Verify Step by Step” | https://arxiv.org/abs/2305.20050 | Process supervision / verifier |
| Ong et al., “RouteLLM: Learning to Route LLMs with Preference Data” | https://arxiv.org/abs/2406.18665 | Learned routing, cost/quality trade-off |
| RouteLLM repository | https://github.com/lm-sys/RouteLLM | Router variants (`mf`, `sw_ranking`, `bert`, `causal_llm`) |

## Appendix B — Commands and outputs

All commands were run in this worktree; no product file was modified.

**B.1 Focused code tests (5 passed).**

```text
$ .venv/bin/python3 -m pytest -q tests/search/test_local_reranker_binding.py \
    tests/llm_dispatch/test_discovery_inference_profiles.py -k 'reranker or decision'
collected 37 items / 32 deselected / 5 selected
tests/search/test_local_reranker_binding.py ...                          [ 60%]
tests/llm_dispatch/test_discovery_inference_profiles.py ..               [100%]
======================= 5 passed, 32 deselected in 0.63s =======================
```

**B.2 The synthetic benchmark is saturated, not a discriminator.**

```text
$ .venv/bin/python3 benchmarks/search_relevance.py \
    --package-root packages/tofu-search --repeats 1 --output "$T/search-baseline.json"
{"scope": "synthetic ranking and excerpt regression; no live retrieval or agent claim",
 "case_count": 25,
 "metrics": {"hit_at_1": 1.0, "reciprocal_rank": 1.0, "ndcg": 1.0, "fact_recall": 1.0}}
```

**B.3 Read-only model-routing inventory (no secrets printed).**

```text
authority rows: 1
providers: 4 offerings: 62 models: 105 deployments: 62 credentials: 6
provider: auto_vllm_8000
provider: bailian_token_plan
provider: oauth_codex
provider: opencode_go
capabilities vocabulary in use: ['audio_gen', 'cheap', 'image_gen', 'text',
  'thinking', 'transcription', 'tts', 'video', 'video_gen', 'vision']
contains decision: True
contains systemone: False
contains logprob: False
contains structured: False
contains rerank: False
```

The `decision` hit is the non-callable draft:

```text
offering[8]:
  pending_model_id = decision-model-preview
  identity_state = "pending_identity"
  inherited_model_fields = ["capabilities", "context_window"]
  capabilities = ["text"]
  context_window = 32768
  enabled = false
connection base_url = https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1
```

**B.4 Capability gaps.**

```text
$ rg -n "'decision'" lib/model_info/capability_taxonomy.py
NO decision in capability_taxonomy
$ rg -n -i 'logprob' lib/ --glob '*.py'
lib/llm/request_repair.py:82:    # ``top_logprobs`` is rejected without ``logprobs``.
lib/llm/request_repair.py:83:    'logprobs': ('logprobs', 'top_logprobs'),
lib/llm/llm_errors.py:1164:    'logprobs': 'logprobs',
```

**B.5 The local reranker artifact was not found in the checked locations (pre-pilot state; superseded by §5.9).**

```text
$ find "$HOME/.cache" /mnt/rangehow/github-recovery-2026-11/ToFu/data \
    /mnt/rangehow/github-recovery-2026-11/ToFu/uploads \
    -maxdepth 5 -iname '*qwen3*reranker*' -print
(no output)
```

**B.6 Production caller check.**

```text
$ rg -n 'bind_search_reranking' . --glob '!node_modules/**' --glob '!*.map'
./lib/search/search_bridge.py:246:def bind_search_reranking(reranker, *, cancel_event=None):
./tests/search/test_local_reranker_binding.py:7:from lib.search.search_bridge import bind_search_reranking
...
```

No production call site. The only non-test match is the definition.

## Appendix C — Acceptance mapping

| # | Acceptance check | Where met |
|---|---|---|
| 1 | Disambiguate “decision model” with primary sources; say where “LLM classifier” is right/incomplete | §1.1–1.7; Appendix A |
| 2 | Verify current endpoint capabilities (logprobs, structured output, classification, rerank); distinguish documented vs usable; no credentials printed | §2.1–2.3; Appendix B.3–B.5 |
| 3 | Ranked ToFu candidates with current file:line, improvement, risk, falsifiable metric | §3.1–3.7 |
| 4 | Hard red lines: never replace deterministic decisions with probabilities; model only advises | §4 |
| 5 | One executable shadow/offline pilot: baseline, labels, metrics incl. calibration and FP/FN costs, cost estimate, threshold, rollback; no external side effects / no private data to a new provider | §5 |
| 6 | One highest-leverage recommendation with why, expected gain, uncertainty | §6 |
| 7 | Read-only research + document; no product code changed; citations verifiable; verified/documented/estimated separated | §0.1; §7; Appendix B |
