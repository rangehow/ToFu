#!/usr/bin/env python3
"""Offline evidence catalog: import/list/report; no database or network access.

Authority: contracts/db_performance_catalog_v1.json.
Content-addressed owner namespaces retain source bytes and normalized runs.
"""
import argparse
import base64
import json
import os
from pathlib import Path
import stat
import sys
import tempfile

PROJECT = Path(__file__).resolve().parents[1]
FORMAT = "db-performance-catalog/v1"
MAX_SOURCE_BYTES = 16 * 1024 * 1024
MAX_OUTPUT_BYTES = MAX_SOURCE_BYTES
SCHEMA = json.loads((PROJECT / "contracts/db_performance_catalog_v1.json").read_text())


class CatalogError(ValueError):
    """Invalid evidence, unsafe paths, or an invalid comparison."""


def _call(op, payload, *, wrap_value_error=False):
    root = str(PROJECT)
    if root not in sys.path:
        sys.path.insert(0, root)
    from tofu_db import _ops_rust_bridge
    try:
        return _ops_rust_bridge.call(f"scripts.db_performance_catalog.{op}", payload)
    except _ops_rust_bridge.RustRpcError as exc:
        if exc.error_type == "CatalogError":
            raise CatalogError(exc.message) from None
        raise
    except UnicodeEncodeError as exc:
        raise CatalogError("XML-forbidden codepoint in evidence") from exc
    except ValueError as exc:
        if wrap_value_error and not isinstance(exc, CatalogError):
            raise CatalogError(str(exc)) from exc
        raise


def _b64(data):
    return base64.b64encode(data.encode("utf-8") if isinstance(data, str) else bytes(data)).decode("ascii")


def canonical(value): return _call("canonical", {"value": value}).encode("utf-8")
def digest(data): return _call("digest", {"data_b64": _b64(data)})
def name(value): return _call("name", {"value": value})
def identifier(value): return _call("identifier", {"value": value})
def parse(data): return _call("parse", {"data_b64": _b64(data)})
def validate(payload): return _call("validate", {"payload": payload}, wrap_value_error=True)
def normalize(source): return _call("normalize", {"source": source}, wrap_value_error=True)
def budget_gate(acceptance, metric, value): return _call("budget_gate", {"acceptance": acceptance, "metric": metric, "value": value})
def normalize_payload(source): return _call("normalize_payload", {"source": source}, wrap_value_error=True)
def compare(baseline_run, candidate_run, baseline, candidate): return _call("compare", {"baseline_run": baseline_run, "candidate_run": candidate_run, "baseline": baseline, "candidate": candidate}, wrap_value_error=True)
def render_rich_response(report): return _call("render_rich_response", {"report": report}, wrap_value_error=True)
def render_markdown(report): return _call("render_markdown", {"report": report}, wrap_value_error=True)
def render_svg(report): return _call("render_svg", {"report": report}, wrap_value_error=True)


def safe_path(path, create=False):
    path = Path(path).expanduser()
    if ".." in path.parts:
        raise CatalogError("path traversal refused")
    path = path.absolute()
    for component in reversed([path, *path.parents]):
        if component.is_symlink():
            raise CatalogError("symlink refused: " + str(component))
    if create:
        path.mkdir(parents=True, exist_ok=True)
        for component in [path, *path.parents]:
            if component.parent == component:
                break
            fsync_directory(component.parent)
    return path


def fsync_directory(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def immutable_write(path, data):
    path = safe_path(path)
    safe_path(path.parent, create=True)
    fd, temporary = tempfile.mkstemp(prefix=".pending-", dir=path.parent)
    try:
        with os.fdopen(fd, "wb") as stream:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        try:
            os.link(temporary, path)
        except FileExistsError:
            if read_bytes(path) != data:
                raise CatalogError("immutable object conflict: " + str(path))
        fsync_directory(path.parent)
    finally:
        os.unlink(temporary)
        fsync_directory(path.parent)


def read_bytes(path):
    path = safe_path(path)
    fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
    with os.fdopen(fd, "rb") as stream:
        if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
            raise CatalogError("only regular files are accepted")
        data = stream.read(MAX_SOURCE_BYTES + 1)
    if len(data) > MAX_SOURCE_BYTES:
        raise CatalogError("evidence/object exceeds 16 MiB")
    return data


class Catalog:
    def __init__(self, root, owner, version):
        self.owner, self.version = name(owner), name(version)
        self.root = safe_path(root)
        self.namespace = self.root / self.owner
        self.runs = self.namespace / self.version / "runs"

    def import_source(self, source_path):
        raw = read_bytes(source_path)
        prepared = _call("prepare_import", {"raw_b64": _b64(raw), "owner": self.owner,
                                            "version": self.version, "max_source_bytes": MAX_SOURCE_BYTES})
        immutable_write(self.namespace / "sources" / (prepared["source_sha256"] + ".json"), raw)
        immutable_write(self.runs / (prepared["run_id"] + ".json"), base64.b64decode(prepared["encoded_b64"]))
        self.load(prepared["run_id"])
        return prepared["run_id"]

    def load(self, run_id, version=None):
        run_id, version = identifier(run_id), name(version or self.version)
        raw = read_bytes(self.namespace / version / "runs" / (run_id + ".json"))
        verified = _call("verify_run_bytes", {"raw_b64": _b64(raw), "run_id": run_id, "owner": self.owner, "version": version})
        source = read_bytes(self.namespace / "sources" / (verified["source_sha256"] + ".json"))
        _call("verify_source_provenance", {"source_b64": _b64(source), "source_sha256": verified["source_sha256"], "expected_evidence": verified["run"]["evidence"]})
        return verified["run"]

    def list_runs(self, limit=100, offset=0):
        safe_path(self.runs)
        run_ids = _call("list_run_ids", {"runs_dir": str(self.runs), "limit": limit, "offset": offset})
        return [_call("summarize_run", {"run_id": rid, "run": self.load(rid)}) for rid in run_ids]

    def report(self, run_id, baseline, candidate, baseline_id=None, baseline_version=None, output_dir=None):
        candidate_run, baseline_run = self.load(run_id), self.load(baseline_id or run_id, baseline_version)
        bundle = _call("build_report_bundle", {
            "baseline_run": baseline_run, "candidate_run": candidate_run, "baseline": baseline, "candidate": candidate,
            "run_id": run_id, "baseline_id": baseline_id or run_id, "max_output_bytes": MAX_OUTPUT_BYTES,
        })
        output, report_id = safe_path(output_dir or self.namespace / self.version / "reports", create=True), bundle["report_id"]
        for suffix, encoded_b64 in bundle["outputs_b64"].items():
            immutable_write(output / (report_id + "." + suffix), base64.b64decode(encoded_b64))
        return {"report_id": report_id, "files": {s: str(output / (report_id + "." + s)) for s in ("svg", "md", "json", "rich.json")}, "comparison": bundle["comparison"]}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    for command in ("import", "list", "report"):
        sub = commands.add_parser(command)
        sub.add_argument("--owner", required=True)
        sub.add_argument("--version", required=True)
        sub.add_argument("--catalog", default=str(PROJECT / "data/benchmarks/performance"))
        if command == "list":
            sub.add_argument("--limit", type=int, default=100)
            sub.add_argument("--offset", type=int, default=0)
        elif command == "import":
            sub.add_argument("--source", required=True)
        else:
            for flag in ("--id", "--baseline", "--candidate"):
                sub.add_argument(flag, required=True)
            for flag in ("--baseline-id", "--baseline-version", "--output-dir"):
                sub.add_argument(flag)
    args = parser.parse_args(argv)
    try:
        catalog = Catalog(args.catalog, args.owner, args.version)
        if args.command == "import":
            result = {"id": catalog.import_source(args.source)}
        elif args.command == "list":
            result = catalog.list_runs(args.limit, args.offset)
        else:
            if args.baseline_version and not args.baseline_id:
                raise CatalogError("--baseline-version requires --baseline-id")
            result = catalog.report(args.id, args.baseline, args.candidate, args.baseline_id, args.baseline_version, args.output_dir)
        print(json.dumps(result, indent=2, allow_nan=False))
        return 0
    except (CatalogError, OSError, ValueError, KeyError, TypeError, OverflowError, RecursionError) as exc:
        print("catalog error: " + str(exc), file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
