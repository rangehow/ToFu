"""Explicit resumable migration/rollback gate: legacy SQLite → Tofu-DB."""

from __future__ import annotations

import argparse
import base64
from dataclasses import dataclass
import os
from pathlib import Path
import sys
import time
from typing import Any, Callable, Iterable, Iterator, Mapping, Sequence

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from lib.storage.authority_discovery import resolve_readonly_sqlite_authority  # noqa: E402
from lib.storage.tofudb_migration.offline_maintenance import open_readonly_sqlite_authority  # noqa: E402
from tofu_db.wire import StorageV2Error, StorageV2Session  # noqa: E402

PAGE_ROWS, PAGE_BYTES, CHECKPOINT_VERSION = 1_000, 8 * 1024 * 1024, 1
FAULT_ENV, FAULT_EXIT_CODE, OP_DEADLINE_MS = "TOFUDB_MIGRATE_FAULT_AFTER_OPS", 3, 30_000
RECORD_DROP_FIELDS, WALLET_DROP_FIELDS = frozenset({"updated_at_ms"}), frozenset({"updated_at"})


class MigrationError(RuntimeError):
    """One fail-closed migration/verification failure."""


def _call(op: str, payload: dict[str, Any] | None = None) -> Any:
    from tofu_db import _ops_rust_bridge
    try:
        return _ops_rust_bridge.call(f"scripts.tofudb_migrate.{op}", payload or {})
    except _ops_rust_bridge.RustRpcError as exc:
        if exc.error_type == "MigrationError":
            raise MigrationError(exc.message) from None
        raise


def digest_documents(documents: Iterable[Any]) -> str:
    return str(_call("digest_documents", {"documents": list(documents)}))


def _paged_rows(connection: Any, table: str, columns: Sequence[str], key_columns: Sequence[str]) -> Iterator[dict[str, Any]]:
    last: list[Any] | None = None
    while True:
        q = _call("paged_query", {"table": table, "columns": list(columns), "key_columns": list(key_columns), "last": last, "page_rows": PAGE_ROWS})
        rows = connection.execute(q["sql"], tuple(q["params"])).fetchall()
        if not rows:
            return
        docs = [{col: row[col] for col in columns} for row in rows]
        _call("validate_page_bytes", {
            "table": table, "page_bytes": PAGE_BYTES,
            "rows": [[{"__bytes_len": len(v)} if isinstance(v, (bytes, bytearray, memoryview)) else (v if isinstance(v, str) else 0) for v in d.values()] for d in docs],
        })
        yield from docs
        if len(rows) < PAGE_ROWS:
            return
        last = [rows[-1][col] for col in key_columns]


class ReplayContext:
    """One storage.v2 session plus the bounded fault-injection counter."""

    def __init__(self, session: StorageV2Session, fault_after_ops: int | None):
        self._session, self._fault_after_ops, self.replayed_ops = session, fault_after_ops, 0

    def command(self, operation: str, payload: Mapping[str, Any], command_id: str) -> Any:
        return self._call(operation, payload, command_id=command_id)

    def query(self, operation: str, payload: Mapping[str, Any]) -> Any:
        return self._call(operation, payload, command_id=None)

    def _call(self, operation: str, payload: Mapping[str, Any], command_id: str | None) -> Any:
        response = self._session.request(
            operation, dict(payload), command_id=command_id,
            deadline_unix_ms=int(time.time() * 1000) + OP_DEADLINE_MS,
        )
        response.raise_for_error()
        self.replayed_ops += 1
        if self._fault_after_ops is not None and self.replayed_ops >= self._fault_after_ops:
            print(f"tofudb-migrate: injected fault after {self.replayed_ops} operations", file=sys.stderr, flush=True)
            os._exit(FAULT_EXIT_CODE)
        return response.value()


def _conflict(error: StorageV2Error) -> bool:
    return bool(_call("is_conflict_error", {"code": error.code, "message": str(error)}))


def _run_step(ctx: ReplayContext, step: Mapping[str, Any]) -> Any:
    return ctx.command(step["operation"], step["payload"], step["command_id"])


def _credential_scan(connection: Any) -> Iterator[dict[str, Any]]:
    s = _call("domain_scan_schema", {"domain": "credential"})
    rows = [
        {k: ({"__tofu_t": "B", "v": base64.b64encode(bytes(v)).decode("ascii")} if isinstance(v, (bytes, bytearray, memoryview)) else v) for k, v in r.items()}
        for r in _paged_rows(connection, s["table"], s["columns"], s["key_columns"])
    ]
    return iter(_call("credential_transform_rows", {"rows": rows}))


def _credential_replay(ctx: ReplayContext, document: dict[str, Any]) -> None:
    plan = _call("credential_replay_plan", {"document": document})
    try:
        _run_step(ctx, plan["create"])
    except StorageV2Error as error:
        if not _conflict(error):
            raise
        if upd := plan.get("on_conflict_update"):
            try:
                _run_step(ctx, upd)
            except StorageV2Error as update_error:
                if not _conflict(update_error):
                    raise
    for step in plan["after"]:
        _run_step(ctx, step)


def _billing_scan(connection: Any) -> Iterator[dict[str, Any]]:
    s = _call("domain_scan_schema", {"domain": "billing"})
    for key, op in (("wallets", "billing_transform_wallets"), ("ledger", "billing_transform_ledger")):
        spec = s[key]
        yield from _call(op, {"rows": list(_paged_rows(connection, spec["table"], spec["columns"], spec["key_columns"]))})


def _billing_target_documents(ctx: ReplayContext, documents: list[dict[str, Any]]) -> Iterator[Any]:
    plan = _call("billing_target_plan", {"documents": documents})
    wallets = [ctx.query("billing.wallet.get", {"user_id": uid}) for uid in plan["wallet_user_ids"]]
    ledger_by_user: list[list[dict[str, Any]]] = []
    for uid in plan["ledger_user_ids"]:
        entries: list[dict[str, Any]] = []
        offset = 0
        while True:
            page = ctx.query("billing.ledger.list", {"user_id": uid, "limit": PAGE_ROWS, "offset": offset, "kinds": []})
            entries.extend(page)
            if len(page) < PAGE_ROWS:
                break
            offset += len(page)
        ledger_by_user.append(entries)
    return iter(_call("billing_target_projection", {"wallets": wallets, "ledger_by_user": ledger_by_user}))


def _record_scan(connection: Any) -> Iterator[dict[str, Any]]:
    from lib.storage.tofudb_migration.codecs import load_record_value as _load_record_value

    s = _call("domain_scan_schema", {"domain": "record"})
    for row in _paged_rows(connection, s["table"], s["columns"], s["key_columns"]):
        yield {"namespace": row["namespace"], "key": row["record_key"], "value": _load_record_value(row["namespace"], row["value_json"]), "version": int(row["version"])}


def _record_replay(ctx: ReplayContext, document: dict[str, Any]) -> None:
    current = ctx.query("record.get", {"namespace": document["namespace"], "key": document["key"]})
    plan = _call("record_replay_plan", {"document": document, "current": current})
    target_version = int(plan["target_version"])
    for step in plan["steps"]:
        result = _run_step(ctx, step)
        if not step["is_last"] and int(result["version"]) >= target_version:
            raise MigrationError(f"record {document['namespace']}/{document['key']}: version ladder overshot")


@dataclass(frozen=True)
class DomainSpec:
    """One migratable domain: scan → replay → digest, both authorities."""

    name: str
    depends_on: Sequence[str]
    scan: Callable[[Any], Iterator[dict[str, Any]]]
    replay: Callable[[ReplayContext, list[dict[str, Any]]], None]
    legacy_projection: Callable[[list[dict[str, Any]]], Iterator[Any]]
    target_projection: Callable[[ReplayContext, list[dict[str, Any]]], Iterator[Any]]

    def __post_init__(self) -> None:
        object.__setattr__(self, "depends_on", tuple(self.depends_on))


def domain_registry() -> dict[str, DomainSpec]:
    def _legacy(name: str):
        return lambda docs: iter(_call("domain_legacy_projection", {"domain": name, "documents": docs}))

    specs = [
        DomainSpec(
            "credential", (), _credential_scan, lambda ctx, docs: [_credential_replay(ctx, d) for d in docs],
            _legacy("credential"), lambda ctx, docs: (ctx.query("credential.identify", {"secret_hash": d["secret_hash"]}) for d in docs),
        ),
        DomainSpec(
            "billing", (), _billing_scan, lambda ctx, docs: [_run_step(ctx, s) for s in _call("billing_replay_plan", {"documents": docs})],
            _legacy("billing"), _billing_target_documents,
        ),
        DomainSpec(
            "record", (), _record_scan, lambda ctx, docs: [_record_replay(ctx, d) for d in docs], _legacy("record"),
            lambda ctx, docs: iter(_call("drop_fields", {"value": [ctx.query("record.get", {"namespace": d["namespace"], "key": d["key"]}) for d in docs], "fields": list(RECORD_DROP_FIELDS)})),
        ),
    ]
    registry = {spec.name: spec for spec in specs}
    ordered_domains(registry)
    return registry


def ordered_domains(registry: Mapping[str, DomainSpec]) -> list[DomainSpec]:
    names = _call("ordered_domains", {"domains": [{"name": s.name, "depends_on": list(s.depends_on)} for s in registry.values()]})
    return [registry[name] for name in names]


class Checkpoint:
    """Durable per-domain resume cursor (atomic rename publication)."""

    def __init__(self, path: Path):
        self._path, self._state = path, _call("checkpoint_load", {"path": str(path)})

    def domain(self, name: str) -> dict[str, Any] | None:
        entry = self._state.get("domains", {}).get(name)
        return entry if isinstance(entry, dict) else None

    def complete_domain(self, name: str, *, rows: int, replayed_ops: int, legacy_digest: str) -> None:
        self._state = _call("checkpoint_complete_domain", {
            "path": str(self._path), "state": self._state, "name": name,
            "rows": int(rows), "replayed_ops": int(replayed_ops), "legacy_digest": legacy_digest,
        })


def run_migration(
    *, legacy_path: Path, session: StorageV2Session, checkpoint_path: Path,
    domain_names: Sequence[str] | None = None, fault_after_ops: int | None = None,
) -> dict[str, Any]:
    registry = domain_registry()
    selected = [registry[n] for n in _call("select_domains", {
        "ordered": [s.name for s in ordered_domains(registry)],
        "requested": list(domain_names) if domain_names is not None else None,
    })]
    connection, checkpoint, ctx = open_readonly_sqlite_authority(legacy_path), Checkpoint(checkpoint_path), ReplayContext(session, fault_after_ops)
    report: dict[str, Any] = _call("init_report", {"source": str(legacy_path), "checkpoint": str(checkpoint_path)})
    try:
        for spec in selected:
            documents = list(spec.scan(connection))
            rows, legacy_digest = len(documents), digest_documents(spec.legacy_projection(documents))
            resumed = bool(_call("checkpoint_is_resumed", {"state": checkpoint._state, "name": spec.name, "rows": rows, "legacy_digest": legacy_digest})["resumed"])
            ops_before = ctx.replayed_ops
            if not resumed:
                spec.replay(ctx, documents)
                checkpoint.complete_domain(spec.name, rows=rows, replayed_ops=ctx.replayed_ops - ops_before, legacy_digest=legacy_digest)
            target_digest = digest_documents(spec.target_projection(ctx, documents))
            prior = checkpoint.domain(spec.name) or {}
            built = _call("build_domain_report_entry", {
                "legacy_count": rows, "target_count": rows, "legacy_sha256": legacy_digest,
                "target_sha256": target_digest, "resumed": resumed, "replayed_ops": int(prior.get("replayed_ops", 0)),
            })
            report["domains"][spec.name] = built["entry"]
            if not built["match"]:
                report["ok"] = False
    finally:
        connection.close()
    return report


def _parse_args(argv: Sequence[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Resumable legacy-SQLite → Tofu-DB migration gate")
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--db", help="explicit legacy SQLite authority path")
    source.add_argument("--data-dir", help="deployment data dir for fail-closed authority auto-resolution")
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, required=True, help="tofu-db serve storage.v2 port")
    parser.add_argument("--secret", help="storage.v2 shared secret (or TOFUDB_V2_SECRET env, 32..256 ASCII)")
    parser.add_argument("--owner-id", type=int, required=True)
    parser.add_argument("--tenant-id", type=int, default=None)
    parser.add_argument("--checkpoint", required=True, help="durable resume cursor file")
    parser.add_argument("--report", help="write the JSON report here")
    parser.add_argument("--domains", help="comma-separated subset of registered domains")
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    args = _parse_args(argv)
    secret = args.secret or os.environ.get("TOFUDB_V2_SECRET", "")
    fault_raw = os.environ.get(FAULT_ENV, "").strip()
    try:
        db_resolved = str(Path(args.db).expanduser().resolve()) if args.db else None
        cli = _call("validate_cli_args", {"secret": secret, "fault_raw": fault_raw, "domains_arg": args.domains, "db": db_resolved})
        if not cli["secret_ok"]:
            print("tofudb-migrate: secret must be 32..256 bytes", file=sys.stderr)
            return 2
        legacy_path = Path(db_resolved) if db_resolved is not None else resolve_readonly_sqlite_authority(args.data_dir).path
        with StorageV2Session(args.host, args.port, secret.encode("utf-8"), owner_id=args.owner_id, tenant_id=args.tenant_id, timeout=30.0) as session:
            report = run_migration(
                legacy_path=legacy_path, session=session, checkpoint_path=Path(args.checkpoint),
                domain_names=cli["domains"], fault_after_ops=cli["fault_after_ops"],
            )
    except (MigrationError, StorageV2Error, FileNotFoundError, OSError) as error:
        print(f"tofudb-migrate: {error}", file=sys.stderr)
        return 1
    rendered = _call("render_report", {"report": report, "report_path": args.report})
    if not args.report:
        sys.stdout.write(rendered)
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
