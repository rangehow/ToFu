#!/usr/bin/env python3
"""Validate the authored storage operation catalog contract.

Authority: ``contracts/storage_operations_v1.json`` is the self-contained
authored JSON contract (Rust rewrite Phase 0, docs/RUST_REWRITE_EVIDENCE.md).
Normal check mode validates ``contracts/storage_operations_v1.json`` directly
without importing ``lib.storage_authority_sql`` (checking ``operationCount``,
``operationsSha256``, operation schema, sorting/uniqueness, and the shared
task-event read-guard contract). Pass ``--check-python-sidecar`` explicitly to
cross-check the legacy Python PostgreSQL sidecar operation registry as well.

The clients derived from the catalog

    packages/tofu-db/src/generated_storage_operations.rs
    scripts/generated_storage_operations.py, tofu_db/generated_contract.py

are rendered by ``tofu-xtask contracts`` (packages/tofu-xtask; ``make
contracts`` / ``make contracts-check``). Their header still names this script:
those bytes are part of the storage contract identity the engine shares, so the
text is frozen (packages/tofu-xtask/src/storage_operations.rs).

The catalog records no SQL or handler implementation details. Its
``generatedBy`` key is a frozen legacy field name: the file is an external
input of the Tofu-DB engine fingerprint, so renaming the key would demand a
new engine build for no behaviour change.
"""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import sys
from typing import Any

REPOSITORY_ROOT = Path(__file__).resolve().parents[1]
if str(REPOSITORY_ROOT) not in sys.path:
    sys.path.insert(0, str(REPOSITORY_ROOT))

CATALOG = REPOSITORY_ROOT / "contracts" / "storage_operations_v1.json"
_REQUIRED_OP_KEYS = frozenset({
    "name",
    "domain",
    "kind",
    "receiptRequired",
    "transactionTimeoutSeconds",
    "ownerScope",
})
_OPTIONAL_OP_KEYS = frozenset({"receiptWhenTrue"})
_ALLOWED_OP_KINDS = frozenset({"query", "command", "maintenance"})


def _normalized_operation(raw: Any) -> dict[str, Any]:
    if not isinstance(raw, dict):
        raise ValueError("operation entry must be a JSON object")
    keys = set(raw.keys())
    missing = sorted(_REQUIRED_OP_KEYS - keys)
    extra = sorted(keys - (_REQUIRED_OP_KEYS | _OPTIONAL_OP_KEYS))
    if missing or extra:
        raise ValueError(
            f"operation {raw.get('name')!r} has invalid keys (missing={missing}, extra={extra})"
        )
    name = raw["name"]
    domain = raw["domain"]
    kind = raw["kind"]
    receipt_required = raw["receiptRequired"]
    timeout_s = raw["transactionTimeoutSeconds"]
    owner_scope = raw["ownerScope"]
    if not isinstance(name, str) or not name.strip():
        raise ValueError("operation name must be a non-empty string")
    if not isinstance(domain, str) or not domain.strip():
        raise ValueError(f"{name}: domain must be a non-empty string")
    if kind not in _ALLOWED_OP_KINDS:
        raise ValueError(f"{name}: invalid kind {kind!r}")
    if type(receipt_required) is not bool:
        raise ValueError(f"{name}: receiptRequired must be boolean")
    if timeout_s is not None and (type(timeout_s) not in (int, float) or timeout_s <= 0):
        raise ValueError(f"{name}: transactionTimeoutSeconds must be null or positive")
    if owner_scope != "handler-enforced":
        raise ValueError(f"{name}: ownerScope must be 'handler-enforced'")
    normalized: dict[str, Any] = {
        "name": name,
        "domain": domain,
        "kind": kind,
        "receiptRequired": receipt_required,
        **(
            {"receiptWhenTrue": raw["receiptWhenTrue"]}
            if "receiptWhenTrue" in raw and raw["receiptWhenTrue"] is not None
            else {}
        ),
        "transactionTimeoutSeconds": timeout_s,
        "ownerScope": owner_scope,
    }
    return normalized


def _document() -> dict[str, Any]:
    """Build the canonical self-contained catalog document from JSON contract + event guard."""
    from lib.task_replay.task_event_contract import (
        EVENT_READ_GUARD_CONTRACT, EVENT_READ_GUARD_SCOPED_CONTRACT,
        EVENT_READ_GUARD_MAX_TYPES,
    )

    loaded = json.loads(CATALOG.read_text(encoding="utf-8"))
    if not isinstance(loaded, dict):
        raise ValueError("storage operations catalog must be a JSON object")
    schema_version = loaded.get("sourceSchemaVersion")
    registry_version = loaded.get("sourceRegistryVersion")
    if type(schema_version) is not int or schema_version < 1:
        raise ValueError("sourceSchemaVersion must be a positive integer")
    if type(registry_version) is not int or registry_version < 1:
        raise ValueError("sourceRegistryVersion must be a positive integer")
    raw_ops = loaded.get("operations")
    if not isinstance(raw_ops, list) or not raw_ops:
        raise ValueError("operations must be a non-empty list")
    operations = [_normalized_operation(item) for item in raw_ops]
    operations.sort(key=lambda item: item["name"])
    canonical_operations = json.dumps(
        operations, ensure_ascii=False, separators=(",", ":"), sort_keys=True
    ).encode("utf-8")
    return {
        "format": "tofu.storage-operation-catalog.v1",
        "generatedBy": "scripts/gen_storage_operation_catalog.py",
        "sourceProtocol": "storage.v1",
        "sourceSchemaVersion": schema_version,
        "sourceRegistryVersion": registry_version,
        "operationCount": len(operations),
        "operationsSha256": hashlib.sha256(canonical_operations).hexdigest(),
        "operations": operations,
        "eventReadGuardContract": EVENT_READ_GUARD_CONTRACT,
        "eventReadGuardScopedContract": EVENT_READ_GUARD_SCOPED_CONTRACT,
        "eventReadGuardMaxTypes": EVENT_READ_GUARD_MAX_TYPES,
    }


def _python_sidecar_document() -> dict[str, Any]:
    """Optional cross-check against the legacy Python PostgreSQL sidecar registry."""
    from importlib import import_module

    from lib.storage_authority_sql.operation_domains import REGISTRY_VERSION
    from lib.storage_authority_sql.operation_registry import _DOMAIN_MODULES
    from lib.storage_authority_sql.schema import SCHEMA_VERSION
    from lib.task_replay.task_event_contract import (
        EVENT_READ_GUARD_CONTRACT, EVENT_READ_GUARD_SCOPED_CONTRACT,
        EVENT_READ_GUARD_MAX_TYPES,
    )

    operations: list[dict[str, Any]] = []
    for domain in _DOMAIN_MODULES:
        module = import_module(
            f"lib.storage_authority_sql.operation_domains.{domain}"
        )
        for name, spec in module.OPERATIONS.items():
            operations.append({
                "name": name,
                "domain": domain,
                "kind": spec.kind,
                "receiptRequired": bool(spec.receipt_required),
                **({"receiptWhenTrue": spec.receipt_when_true}
                   if spec.receipt_when_true is not None else {}),
                "transactionTimeoutSeconds": spec.transaction_timeout_s,
                "ownerScope": "handler-enforced",
            })
    operations.sort(key=lambda item: item["name"])
    canonical_operations = json.dumps(
        operations, ensure_ascii=False, separators=(",", ":"), sort_keys=True
    ).encode("utf-8")
    return {
        "format": "tofu.storage-operation-catalog.v1",
        "generatedBy": "scripts/gen_storage_operation_catalog.py",
        "sourceProtocol": "storage.v1",
        "sourceSchemaVersion": SCHEMA_VERSION,
        "sourceRegistryVersion": REGISTRY_VERSION,
        "operationCount": len(operations),
        "operationsSha256": hashlib.sha256(canonical_operations).hexdigest(),
        "operations": operations,
        "eventReadGuardContract": EVENT_READ_GUARD_CONTRACT,
        "eventReadGuardScopedContract": EVENT_READ_GUARD_SCOPED_CONTRACT,
        "eventReadGuardMaxTypes": EVENT_READ_GUARD_MAX_TYPES,
    }


def _catalog_problems(catalog: dict, registry: dict) -> list[str]:
    problems: list[str] = []
    canonical = json.dumps(
        catalog["operations"], ensure_ascii=False, separators=(",", ":"), sort_keys=True
    ).encode("utf-8")
    if hashlib.sha256(canonical).hexdigest() != catalog["operationsSha256"]:
        problems.append("operationsSha256 does not describe the catalog operations")
    if len(catalog["operations"]) != catalog["operationCount"]:
        problems.append("operationCount does not match the catalog operations")
    names = [operation["name"] for operation in catalog["operations"]]
    if names != sorted(set(names)):
        problems.append("catalog operations are not unique and sorted by name")
    in_catalog = {operation["name"]: operation for operation in catalog["operations"]}
    in_code = {operation["name"]: operation for operation in registry["operations"]}
    for name in sorted(in_code.keys() - in_catalog.keys()):
        problems.append(f"{name}: registered by the sidecar but missing from the catalog")
    for name in sorted(in_catalog.keys() - in_code.keys()):
        problems.append(f"{name}: in the catalog but not registered by the sidecar")
    for name in sorted(in_catalog.keys() & in_code.keys()):
        if in_catalog[name] != in_code[name]:
            problems.append(f"{name}: catalog {in_catalog[name]} != sidecar {in_code[name]}")
    for key, value in registry.items():
        if key not in ("operations", "operationsSha256") and catalog.get(key) != value:
            problems.append(f"{key}: catalog {catalog.get(key)!r} != sidecar {value!r}")
    if not problems and catalog != registry:
        problems.append("catalog key order or extra keys differ from the sidecar projection")
    return problems


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument(
        "--check-python-sidecar",
        action="store_true",
        help="Also cross-check against legacy lib/storage_authority_sql/operation_domains",
    )
    args = parser.parse_args(argv)
    document = json.loads(CATALOG.read_text(encoding="utf-8"))
    try:
        expected = _document()
    except ValueError as exc:
        print(f"contracts/storage_operations_v1.json is invalid: {exc}")
        return 1
    problems = _catalog_problems(document, expected)
    if args.check_python_sidecar:
        problems.extend(_catalog_problems(document, _python_sidecar_document()))
    if problems:
        print("contracts/storage_operations_v1.json validation failed:")
        for problem in problems:
            print(f"  - {problem}")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
