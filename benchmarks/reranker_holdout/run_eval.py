#!/usr/bin/env python3
"""Offline BM25 vs pinned Qwen3-Reranker-0.6B holdout evaluation.

This is a component measurement, not a live-search or agent-task claim. It
loads the predeclared manifest, verifies the public corpus extract and pinned
model bytes, then runs both ranking arms through the production functions
``rerank_by_bm25`` and ``rerank_by_scores``. The candidate arm never adds,
removes or upgrades candidates; it only reorders the admitted pool.

The production scorer allowance is 30.0 s (config.py:269). The offline quality
pass allows QUALITY_TIMEOUT_S only so that a slow host can still produce ranking
scores; the operational arm applies the production rule (a call slower than the
deadline falls back to BM25) and is the arm used by the predeclared decision.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import random
import statistics
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "packages" / "tofu-search"))

from tofu_search.lexical import query_subject  # noqa: E402
from tofu_search.local_rerank import LocalRerankError, LocalReranker  # noqa: E402
from tofu_search.search.rerank import (  # noqa: E402
    build_scoring_texts,
    rerank_by_bm25,
    rerank_by_scores,
)

SEARCH_DEADLINE_S = 30.0
QUALITY_TIMEOUT_S = 180.0
BOOTSTRAP_RESAMPLES = 10_000
BOOTSTRAP_SEED = 20261126
ECE_BINS = 10
NDCG_MIN_DELTA = 0.03
FP_MAX_INCREASE = 0.01
TOP_K = 5


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def dcg(grades: list[int]) -> float:
    return sum((2**grade - 1) / math.log2(index + 2) for index, grade in enumerate(grades))


def query_metrics(order: list[str], grades: dict[str, int], positives: set[str]) -> dict:
    top5 = [grades.get(docid, 0) for docid in order[:TOP_K]]
    ideal = dcg(sorted(grades.values(), reverse=True)[:TOP_K])
    relevant_rank = next((index + 1 for index, grade in enumerate(top5) if grade >= 2), None)
    fn_positives = sum(1 for docid in positives if docid not in order[:TOP_K])
    return {
        "ndcg5": dcg(top5) / ideal if ideal else 0.0,
        "mrr5": 1.0 / relevant_rank if relevant_rank else 0.0,
        "hit1": float(bool(top5 and top5[0] >= 2)),
        "fp_top3": float(any(grade == 0 for grade in top5[:3])),
        "fn": float(fn_positives > 0),
        "fn_positives": fn_positives,
        "top5_grades": top5,
    }


def percentile(values: list[float], fraction: float) -> float:
    ordered = sorted(values)
    index = max(0, math.ceil(fraction * len(ordered)) - 1)
    return ordered[index]


def calibration(pairs: list[tuple[float, int]]) -> dict:
    if not pairs:
        return {"pairs": 0, "brier": None, "ece": None, "bins": []}
    brier = statistics.mean((probability - label) ** 2 for probability, label in pairs)
    bins = []
    ece = 0.0
    for index in range(ECE_BINS):
        low, high = index / ECE_BINS, (index + 1) / ECE_BINS
        members = [
            (probability, label)
            for probability, label in pairs
            if low <= probability < high or (index == ECE_BINS - 1 and probability == 1.0)
        ]
        if not members:
            bins.append({"low": low, "high": high, "count": 0})
            continue
        mean_probability = statistics.mean(probability for probability, _ in members)
        mean_label = statistics.mean(label for _, label in members)
        ece += abs(mean_probability - mean_label) * len(members) / len(pairs)
        bins.append(
            {
                "low": low,
                "high": high,
                "count": len(members),
                "mean_probability": mean_probability,
                "mean_label": mean_label,
            }
        )
    return {"pairs": len(pairs), "brier": brier, "ece": ece, "bins": bins}


def aggregate(rows: list[dict], arm: str) -> dict:
    values = [row[arm] for row in rows]
    return {
        "ndcg5": statistics.mean(value["ndcg5"] for value in values),
        "mrr5": statistics.mean(value["mrr5"] for value in values),
        "hit1": statistics.mean(value["hit1"] for value in values),
        "fp_top3": statistics.mean(value["fp_top3"] for value in values),
        "fn": statistics.mean(value["fn"] for value in values),
        "fn_positives": sum(value["fn_positives"] for value in values),
    }


def paired_bootstrap(differences: list[float]) -> dict:
    rng = random.Random(BOOTSTRAP_SEED)
    count = len(differences)
    means = sorted(
        statistics.mean(rng.choices(differences, k=count))
        for _ in range(BOOTSTRAP_RESAMPLES)
    )
    low = means[int(0.025 * BOOTSTRAP_RESAMPLES)]
    high = means[int(0.975 * BOOTSTRAP_RESAMPLES) - 1]
    return {
        "mean_delta": statistics.mean(differences),
        "ci95_low": low,
        "ci95_high": high,
        "resamples": BOOTSTRAP_RESAMPLES,
        "seed": BOOTSTRAP_SEED,
    }


def verify_model(model_dir: Path) -> dict:
    artifact = json.loads(
        (ROOT / "lib/model_info/local_model_artifacts.json").read_text(encoding="utf-8")
    )["artifacts"][0]
    files = []
    total = 0
    for expected in artifact["source"]["files"]:
        path = model_dir / expected["name"]
        actual_size = path.stat().st_size
        actual_hash = sha256_file(path)
        total += actual_size
        files.append(
            {
                "name": expected["name"],
                "bytes": actual_size,
                "expected_bytes": expected["bytes"],
                "sha256": actual_hash,
                "expected_sha256": expected["sha256"],
                "match": actual_size == expected["bytes"] and actual_hash == expected["sha256"],
            }
        )
    return {
        "artifact_id": artifact["artifact_id"],
        "repository": artifact["source"]["repository"],
        "revision": artifact["source"]["revision"],
        "license": artifact["source"]["license"],
        "total_bytes": total,
        "all_match": all(row["match"] for row in files),
        "files": files,
    }


def load_rows(manifest: dict, passages: dict[str, dict]) -> dict[str, list[dict]]:
    rows = {}
    for query in manifest["queries"]:
        candidates = []
        for candidate in query["candidates"]:
            passage = passages[candidate["docid"]]
            candidates.append(
                {
                    "docid": candidate["docid"],
                    "grade": candidate["grade"],
                    "url": f"https://zh.wikipedia.org/wiki/{candidate['docid']}",
                    "title": passage["title"],
                    "snippet": "",
                    "full_content": passage["text"],
                }
            )
        rows[query["query_id"]] = candidates
    return rows


def run_query(reranker: LocalReranker, query: dict, rows: list[dict]) -> dict:
    grades = {row["docid"]: row["grade"] for row in rows}
    positives = {row["docid"] for row in rows if row["grade"] >= 2}
    baseline = rerank_by_bm25(query["query"], rows, TOP_K)
    baseline_order = [row["docid"] for row in baseline]

    diag = {}
    started = time.monotonic()
    try:
        scores = reranker.score(
            query_subject(query["query"]),
            build_scoring_texts(query["query"], rows),
            timeout=QUALITY_TIMEOUT_S,
            diag=diag,
        )
        ranked = rerank_by_scores(query["query"], rows, TOP_K, scores)
        status = "applied"
    except (LocalRerankError, TimeoutError) as error:
        scores = None
        ranked = baseline
        status = getattr(error, "kind", "timeout")
    wall = time.monotonic() - started
    reranker_order = [row["docid"] for row in ranked] if scores is not None else None
    return {
        "query_id": query["query_id"],
        "query": query["query"],
        "pool_size": len(rows),
        "positives": len(positives),
        "status": status,
        "wall_s": wall,
        "diag_elapsed_s": diag.get("elapsed_seconds"),
        "peak_rss_bytes": diag.get("observed_peak_rss_bytes"),
        "worker": diag.get("worker"),
        "baseline": query_metrics(baseline_order, grades, positives),
        "quality_only": (
            query_metrics(reranker_order, grades, positives) if reranker_order else None
        ),
        "scores": scores,
        "baseline_order": baseline_order,
        "reranker_order": reranker_order,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, required=True)
    parser.add_argument("--manifest-sha256", type=Path, required=True)
    parser.add_argument("--passages", type=Path, required=True)
    parser.add_argument("--corpus-receipt", type=Path, required=True)
    parser.add_argument("--model-dir", type=Path, required=True)
    parser.add_argument("--python-executable", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--workers", type=int, default=4)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()

    manifest_bytes = args.manifest.read_bytes()
    manifest_hash = hashlib.sha256(manifest_bytes.rstrip(b"\n")).hexdigest()
    expected_hash = args.manifest_sha256.read_text(encoding="ascii").strip()
    if manifest_hash != expected_hash:
        raise SystemExit(f"manifest sha256 mismatch: {manifest_hash} != {expected_hash}")
    manifest = json.loads(manifest_bytes)

    receipt = json.loads(args.corpus_receipt.read_text(encoding="utf-8"))
    passages_hash = sha256_file(args.passages)
    if passages_hash != receipt["passages_sha256"]:
        raise SystemExit("passage extract sha256 mismatch")
    passages = {
        row["docid"]: row
        for row in (
            json.loads(line) for line in args.passages.read_text(encoding="utf-8").splitlines()
        )
    }
    if len(passages) != receipt["passages"]:
        raise SystemExit("passage count mismatch")

    model = verify_model(args.model_dir)
    if not model["all_match"]:
        raise SystemExit("pinned model artifact verification failed")

    if args.check:
        print(
            json.dumps(
                {
                    "manifest_sha256": manifest_hash,
                    "queries": len(manifest["queries"]),
                    "passages": len(passages),
                    "model_all_match": model["all_match"],
                    "model_bytes": model["total_bytes"],
                }
            )
        )
        return 0

    rows_by_query = load_rows(manifest, passages)
    queries = manifest["queries"]

    baseline_by_id = {}
    for query in queries:
        rows = rows_by_query[query["query_id"]]
        grades = {row["docid"]: row["grade"] for row in rows}
        positives = {row["docid"] for row in rows if row["grade"] >= 2}
        order = [row["docid"] for row in rerank_by_bm25(query["query"], rows, TOP_K)]
        baseline_by_id[query["query_id"]] = query_metrics(order, grades, positives)

    workers = max(1, min(args.workers, len(queries)))
    buckets = [queries[index::workers] for index in range(workers)]

    def worker_bucket(bucket):
        reranker = LocalReranker(
            args.model_dir, python_executable=str(args.python_executable)
        )
        try:
            return [
                run_query(reranker, query, rows_by_query[query["query_id"]]) for query in bucket
            ]
        finally:
            reranker.close()

    started = time.monotonic()
    with ThreadPoolExecutor(max_workers=workers) as pool:
        futures = [pool.submit(worker_bucket, bucket) for bucket in buckets]
        per_query = []
        for future in futures:
            per_query.extend(future.result())
    wall = time.monotonic() - started
    per_query.sort(key=lambda row: row["query_id"])

    # Operational arm: production deadline applies; slower calls fall back to BM25.
    operational = []
    for row in per_query:
        baseline = baseline_by_id[row["query_id"]]
        elapsed = row["diag_elapsed_s"] if row["diag_elapsed_s"] is not None else row["wall_s"]
        row["latency_s"] = elapsed
        row["would_deadline_fallback"] = elapsed > SEARCH_DEADLINE_S
        if row["status"] == "applied" and not row["would_deadline_fallback"]:
            row["operational"] = row["quality_only"]
            row["operational_arm"] = "reranker"
        else:
            row["operational"] = baseline
            row["operational_arm"] = "bm25_fallback"
        operational.append(row)

    applied = [row for row in per_query if row["status"] == "applied"]
    quality_rows = [
        {"baseline": row["baseline"], "candidate": row["quality_only"]}
        for row in applied
    ]
    operational_rows = [
        {"baseline": row["baseline"], "candidate": row["operational"]} for row in per_query
    ]

    baseline_metrics = aggregate(operational_rows, "baseline")
    operational_metrics = aggregate(operational_rows, "candidate")
    quality_metrics = (
        aggregate(quality_rows, "candidate") if quality_rows else None
    )

    ndcg_differences = [
        row["candidate"]["ndcg5"] - row["baseline"]["ndcg5"] for row in quality_rows
    ]
    bootstrap = paired_bootstrap(ndcg_differences) if ndcg_differences else {
        "mean_delta": None,
        "ci95_low": None,
        "ci95_high": None,
        "resamples": 0,
        "seed": BOOTSTRAP_SEED,
    }

    pairs = []
    for row in applied:
        if row["scores"] is None:
            continue
        grades = {candidate["docid"]: candidate["grade"] for candidate in rows_by_query[row["query_id"]]}
        pairs.extend(
            (score, 1 if grades[docid] >= 2 else 0)
            for docid, score in zip(
                [candidate["docid"] for candidate in rows_by_query[row["query_id"]]],
                row["scores"],
                strict=True,
            )
        )
    calibration_report = calibration(pairs)

    latencies = [row["latency_s"] for row in per_query]
    latency_report = {
        "queries": len(latencies),
        "p50_s": percentile(latencies, 0.50),
        "p95_s": percentile(latencies, 0.95),
        "max_s": max(latencies),
        "workers": workers,
        "wall_s": wall,
        "peak_rss_bytes": max(
            (row["peak_rss_bytes"] or 0) for row in per_query
        ),
        "fallback_rate": sum(row["status"] != "applied" for row in per_query) / len(per_query),
        "deadline_fallback_rate": sum(
            row["status"] != "applied" or row["would_deadline_fallback"] for row in per_query
        )
        / len(per_query),
    }

    checks = {
        "ndcg5_delta_ge_0.03": quality_metrics is not None
        and quality_metrics["ndcg5"] - baseline_metrics["ndcg5"] >= NDCG_MIN_DELTA,
        "bootstrap_ci_excludes_zero": bootstrap["ci95_low"] is not None
        and bootstrap["ci95_low"] > 0,
        "mrr_not_lower": quality_metrics is not None
        and quality_metrics["mrr5"] >= baseline_metrics["mrr5"],
        "hit1_not_lower": quality_metrics is not None
        and quality_metrics["hit1"] >= baseline_metrics["hit1"],
        "fp_top3_increase_le_1pp": quality_metrics is not None
        and quality_metrics["fp_top3"] - baseline_metrics["fp_top3"] <= FP_MAX_INCREASE,
        "p95_within_search_deadline": latency_report["p95_s"] <= SEARCH_DEADLINE_S,
    }
    quality_coverage = len(applied) / len(per_query)
    decision = {
        "adopt_offline_opt_in": all(checks.values()),
        "checks": checks,
        "quality_coverage": quality_coverage,
        "caveats": (
            {
                "quality_coverage_note": (
                    f"{len(per_query) - len(applied)}/{len(per_query)} calls timed out at the "
                    "180 s offline bound and are counted as production fallbacks; coverage is a "
                    "data-validity caveat, not an adoption threshold"
                )
            }
            if quality_coverage < 1.0
            else {}
        ),
        "quality_basis": "pure reranker ranking on all applied queries",
        "deployability_basis": "latency and fallback under the 30 s production deadline",
        "rule": manifest["predeclared_decision_rule"],
    }

    report = {
        "scope": "offline component holdout; no live search, agent-task or default-change claim",
        "manifest": {
            "path": str(args.manifest),
            "sha256": manifest_hash,
            "queries": len(queries),
            "candidates": sum(query["pool_size"] for query in queries),
            "selection": manifest["selection"],
            "source": manifest["source"],
        },
        "environment": {
            "python": sys.version,
            "python_executable": sys.executable,
            "worker_python": str(args.python_executable),
            "pid": os.getpid(),
        },
        "model_artifact": model,
        "corpus_extract": receipt,
        "config": {
            "search_deadline_s": SEARCH_DEADLINE_S,
            "quality_timeout_s": QUALITY_TIMEOUT_S,
            "top_k": TOP_K,
            "workers": workers,
            "batch_size": 8,
            "max_tokens": 1024,
        },
        "metrics": {
            "baseline_bm25": baseline_metrics,
            "candidate_operational": operational_metrics,
            "candidate_quality_only": quality_metrics,
            "paired_bootstrap_ndcg5": bootstrap,
            "calibration": calibration_report,
            "latency": latency_report,
            "decision": decision,
        },
        "per_query": per_query,
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(
        json.dumps(
            {
                "manifest_sha256": manifest_hash,
                "queries": len(queries),
                "baseline": baseline_metrics,
                "candidate_operational": operational_metrics,
                "candidate_quality_only": quality_metrics,
                "bootstrap": bootstrap,
                "calibration": {
                    "pairs": calibration_report["pairs"],
                    "brier": calibration_report["brier"],
                    "ece": calibration_report["ece"],
                },
                "latency": latency_report,
                "decision": decision,
            },
            ensure_ascii=False,
        )
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
