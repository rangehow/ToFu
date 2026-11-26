#!/usr/bin/env python3
"""Build the predeclared Chinese MIRACL dev reranking holdout manifest.

The manifest contains only query ids, candidate docids, grades and provenance;
passage text is fetched separately from the public MIRACL corpus and is never
committed. This script writes the manifest before either ranking arm runs.

Selection is deterministic and salted so it cannot be the prior unsalted
hash sample. Candidate pools deliberately use deep BM25 negatives (ranks
21-1000) rather than the exposed top-20 pool: the candidate sets are fresh
even though the dev queries were used in the earlier 393-query comparison.
"""

from __future__ import annotations

import argparse
import hashlib
import json
from collections import defaultdict
from pathlib import Path

SALT = "tofu-reranker-holdout-2026-11-26"
QUERY_COUNT = 64
NEGATIVES_PER_QUERY = 19
MIN_NEGATIVE_RANK = 21
MAX_NEGATIVE_RANK = 1000

SOURCE = {
    "topics": {
        "url": "https://huggingface.co/datasets/miracl/miracl/resolve/5be20db9509754dadad47689368639fcec739c00/miracl-v1.0-zh/topics/topics.miracl-v1.0-zh-dev.tsv",
        "sha256": "5b284a9aabf08bb2d1c88ed7ea276025c9d23846457c5350dc8d391b5e0d0a13",
        "bytes": 16903,
        "license": "Apache-2.0",
        "dataset": "miracl/miracl",
        "revision": "5be20db9509754dadad47689368639fcec739c00",
        "split": "zh/dev",
    },
    "qrels": {
        "url": "https://huggingface.co/datasets/miracl/miracl/resolve/5be20db9509754dadad47689368639fcec739c00/miracl-v1.0-zh/qrels/qrels.miracl-v1.0-zh-dev.tsv",
        "sha256": "5546474d3dc8139014e6571e9f4041848bb0a314ca6d2d4bac708174d71c59eb",
        "bytes": 94140,
        "license": "Apache-2.0",
        "dataset": "miracl/miracl",
        "revision": "5be20db9509754dadad47689368639fcec739c00",
        "split": "zh/dev",
    },
    "bm25_run": {
        "url": "https://huggingface.co/datasets/miracl/mmteb-miracl-reranking/resolve/6d1962c527217f8927fca80f890f14f36b2802af/data/bm25/zh.gz",
        "sha256_gz": "0c7caf0d6428fcb429cc81107b48e79ffa17ee1824b9d545915c2eba53c58b40",
        "sha256_jsonl": "70615b69447a916e5e9e1eb8fe58a00268ae80cf3ce71a3559ef5430bde76784",
        "license": "Apache-2.0",
        "dataset": "miracl/mmteb-miracl-reranking",
        "revision": "6d1962c527217f8927fca80f890f14f36b2802af",
        "split": "zh dev top-1000 BM25 (Anserini)",
    },
    "corpus": {
        "url": "https://huggingface.co/datasets/miracl/miracl-corpus/tree/d921ec7e349ce0d28daf30b2da9da5ee698bef0d/miracl-corpus-v1.0-zh",
        "license": "Apache-2.0",
        "dataset": "miracl/miracl-corpus",
        "revision": "d921ec7e349ce0d28daf30b2da9da5ee698bef0d",
        "split": "zh train (10 jsonl.gz shards)",
    },
}


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def canonical_bytes(value) -> bytes:
    return json.dumps(
        value, ensure_ascii=False, sort_keys=True, separators=(",", ":")
    ).encode("utf-8")


def rank_key(*parts: str) -> str:
    return hashlib.sha256(("\0".join((SALT, *parts))).encode("utf-8")).hexdigest()


def load_topics(path: Path) -> dict[str, str]:
    topics = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        query_id, query = line.split("\t")
        topics[query_id] = query
    return topics


def load_qrels(path: Path) -> dict[str, dict[str, int]]:
    qrels = defaultdict(dict)
    for line in path.read_text(encoding="utf-8").splitlines():
        query_id, _q0, docid, grade = line.split("\t")
        qrels[query_id][docid] = int(grade)
    return qrels


def load_run(path: Path) -> dict[str, list[tuple[int, str]]]:
    run = defaultdict(list)
    for line in path.read_text(encoding="utf-8").splitlines():
        query_id, _q0, docid, rank, _score, _system = line.split()
        run[query_id].append((int(rank), docid))
    return run


def build(topics, qrels, run) -> dict:
    eligible = [
        query_id
        for query_id in topics
        if any(
            qrels.get(query_id, {}).get(docid, 0) >= 1
            for _rank, docid in run.get(query_id, [])
        )
    ]
    sampled = sorted(eligible, key=lambda query_id: rank_key("query", query_id))[:QUERY_COUNT]
    if len(sampled) != QUERY_COUNT:
        raise ValueError(f"need {QUERY_COUNT} eligible queries, found {len(sampled)}")

    queries = []
    for query_id in sampled:
        ranked = sorted(run[query_id])
        ranked_docids = {docid for _rank, docid in ranked}
        judged = qrels[query_id]
        positives = [docid for docid in judged if judged[docid] >= 1 and docid in ranked_docids]
        if not positives:
            raise ValueError(f"sampled query {query_id} has no retrieved positive")
        positive_set = set(positives)

        deep = [
            docid
            for rank, docid in ranked
            if MIN_NEGATIVE_RANK <= rank <= MAX_NEGATIVE_RANK and docid not in positive_set
        ]
        deep.sort(key=lambda docid: rank_key("negative", query_id, docid))
        negatives = deep[:NEGATIVES_PER_QUERY]

        if len(negatives) < NEGATIVES_PER_QUERY:
            shallow = [
                docid
                for rank, docid in ranked
                if rank < MIN_NEGATIVE_RANK and docid not in positive_set and docid not in negatives
            ]
            shallow.sort(key=lambda docid: rank_key("negative", query_id, docid))
            negatives.extend(shallow[: NEGATIVES_PER_QUERY - len(negatives)])
        if len(negatives) != NEGATIVES_PER_QUERY:
            raise ValueError(f"query {query_id} has only {len(negatives)} negatives")

        candidates = []
        for docid in positives:
            candidates.append({"docid": docid, "grade": 3, "label": 1, "qrel": judged[docid]})
        for docid in negatives:
            # qrel 0 is a human-judged non-relevant passage; absent means the
            # standard pooled-IR unjudged assumption documented in the manifest.
            candidates.append({"docid": docid, "grade": 0, "label": 0, "qrel": judged.get(docid)})
        candidates.sort(key=lambda row: row["docid"])
        queries.append(
            {
                "query_id": query_id,
                "query": topics[query_id],
                "positives": len(positives),
                "pool_size": len(candidates),
                "candidates": candidates,
            }
        )

    manifest = {
        "contract": "tofu.reranker-holdout/v1",
        "created_for": "offline Qwen3-Reranker-0.6B wiring decision; no production change",
        "source": SOURCE,
        "selection": {
            "salt": SALT,
            "eligible": "zh dev queries with at least one qrels-positive docid in the BM25 top-1000 run",
            "eligible_count": len(eligible),
            "query_rule": "sort by sha256(salt + NUL + 'query' + NUL + query_id), take 64",
            "positive_rule": "every qrels-positive docid present in the top-1000 run; grade 3",
            "negative_rule": (
                "19 docids from BM25 ranks 21-1000, excluding that query's retrieved positives; "
                "sort by sha256(salt + NUL + 'negative' + NUL + query_id + NUL + docid), take 19; "
                "fill from ranks 1-20 only if needed"
            ),
            "labels": "MIRACL qrels positive=3; tracked qrels zero=0; unjudged pool member=0 (pooled-IR assumption)",
            "pool_size": "19 negatives plus all retrieved positives (20-29 candidates)",
            "query_count": QUERY_COUNT,
        },
        "query_ids": sampled,
        "queries": queries,
        "predeclared_metrics": {
            "primary": "nDCG@5",
            "secondary": ["MRR@5", "Hit@1", "Brier", "ECE(10 equal-width bins)"],
            "cost": ["FP top-3 rate", "FN grade>=2 outside top-5 rate", "p50/p95 scoring latency", "peak child RSS", "fallback rate"],
        },
        "predeclared_decision_rule": {
            "ndcg5_min_delta": 0.03,
            "paired_bootstrap": "95% percentile CI over 10000 query resamples, seed 20261126; lower bound must exceed 0",
            "mrr_not_lower": True,
            "hit1_not_lower": True,
            "fp_top3_max_increase_pp": 1.0,
            "p95_within_seconds": 30.0,
            "search_deadline_source": "packages/tofu-search/tofu_search/config.py:269 local_rerank_timeout=30.0",
            "no_score_cutoff": True,
        },
    }
    return manifest


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--data-dir", type=Path, required=True)
    parser.add_argument("--out-dir", type=Path, required=True)
    args = parser.parse_args()

    topics_path = args.data_dir / "topics.miracl-v1.0-zh-dev.tsv"
    qrels_path = args.data_dir / "qrels.miracl-v1.0-zh-dev.tsv"
    run_path = args.data_dir / "zh-bm25.jsonl"
    for name, path, expected in (
        ("topics", topics_path, SOURCE["topics"]["sha256"]),
        ("qrels", qrels_path, SOURCE["qrels"]["sha256"]),
        ("bm25_run", run_path, SOURCE["bm25_run"]["sha256_jsonl"]),
    ):
        actual = sha256_file(path)
        if actual != expected:
            raise SystemExit(f"{name} sha256 mismatch: {actual} != {expected}")

    manifest = build(load_topics(topics_path), load_qrels(qrels_path), load_run(run_path))
    args.out_dir.mkdir(parents=True, exist_ok=True)
    payload = canonical_bytes(manifest)
    (args.out_dir / "manifest.json").write_bytes(payload)
    digest = hashlib.sha256(payload).hexdigest()
    (args.out_dir / "manifest.sha256").write_text(digest + "\n", encoding="ascii")
    print(
        json.dumps(
            {
                "queries": len(manifest["queries"]),
                "candidates": sum(row["pool_size"] for row in manifest["queries"]),
                "positives": sum(row["positives"] for row in manifest["queries"]),
                "pool_size_min": min(row["pool_size"] for row in manifest["queries"]),
                "pool_size_max": max(row["pool_size"] for row in manifest["queries"]),
                "manifest_sha256": digest,
            },
            ensure_ascii=False,
        )
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
