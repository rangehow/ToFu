#!/usr/bin/env python3
"""Validate the API v1 model-routing contract and delegate rendering to tofu-xtask.

Canonical sources:
- contracts/api_v1_model_routing.yaml (per-endpoint request/response payloads)
- contracts/model_routing_v2.schema.json (entity-level field authority)
- contracts/provider_offering_recipe_v1.schema.json (onboarding metadata)
- lib/model_info/model_inference_defaults.json (built-in inference facts)

Derived artifacts rendered by ``tofu-xtask api-v1-model-routing``
(packages/tofu-xtask; ``make contracts`` writes them, ``make contracts-check``
checks them):
- lib/generated_api_v1_model_routing.py
- frontend/src/api/api-v1-model-routing.generated.ts
- lib/model_routing/generated_inference_defaults.py

This script keeps the contract and JSON Schema validation checks and delegates
all rendering to ``tofu-xtask api-v1-model-routing``.
"""

from __future__ import annotations

import argparse
import copy
import json
import os
from pathlib import Path
import subprocess
import sys
from typing import Any

import yaml


ROOT = os.path.normpath(os.path.join(os.path.dirname(__file__), ".."))
if ROOT not in sys.path:
    sys.path.insert(0, ROOT)

SOURCE = os.path.join(ROOT, "contracts", "api_v1_model_routing.yaml")
ENTITY_SCHEMA = os.path.join(ROOT, "contracts", "model_routing_v2.schema.json")
RECIPE_SCHEMA = os.path.join(ROOT, "contracts", "provider_offering_recipe_v1.schema.json")
XTASK_MANIFEST = os.path.join(ROOT, "packages", "tofu-xtask", "Cargo.toml")
_RECIPE_PROPERTY_PREFIX = "./provider_offering_recipe_v1.schema.json#/properties/"
_RECIPE_METADATA_FIELDS = frozenset({"category", "catalog_mode", "catalog_source"})
_DEFAULT_PYTHON_OUTPUT = os.path.join(ROOT, "lib", "generated_api_v1_model_routing.py")
_DEFAULT_TYPESCRIPT_OUTPUT = os.path.join(
    ROOT, "frontend", "src", "api", "api-v1-model-routing.generated.ts"
)
_DEFAULT_INFERENCE_DEFAULTS_SOURCE = os.path.join(
    ROOT, "lib", "model_info", "model_inference_defaults.json"
)
_DEFAULT_INFERENCE_DEFAULTS_OUTPUT = os.path.join(
    ROOT, "lib", "model_routing", "generated_inference_defaults.py"
)
PYTHON_OUTPUT = _DEFAULT_PYTHON_OUTPUT
TYPESCRIPT_OUTPUT = _DEFAULT_TYPESCRIPT_OUTPUT
INFERENCE_DEFAULTS_SOURCE = _DEFAULT_INFERENCE_DEFAULTS_SOURCE
INFERENCE_DEFAULTS_OUTPUT = _DEFAULT_INFERENCE_DEFAULTS_OUTPUT

CONTRACT_ID = "tofu.api-v1-model-routing/v1"
ROUTES_BLUEPRINT = "routes.api_v1.providers:api_v1_providers_bp"

EXPECTED_OPERATIONS = (
    ("GET", "/api/v1/model-routing", "getModelRouting"),
    ("PUT", "/api/v1/model-routing", "putModelRouting"),
    ("GET", "/api/v1/providers", "listProviders"),
    ("POST", "/api/v1/providers", "createProvider"),
    ("GET", "/api/v1/providers/templates", "listProviderTemplates"),
    ("POST", "/api/v1/providers/templates/compile", "compileProviderTemplate"),
    ("POST", "/api/v1/providers/probe", "probeProvider"),
    (
        "GET",
        "/api/v1/providers/catpaw/local-import",
        "catpawLocalImportStatus",
    ),
    (
        "POST",
        "/api/v1/providers/catpaw/local-import",
        "catpawLocalImportApply",
    ),
    (
        "POST",
        "/api/v1/providers/catpaw/local-import/login",
        "catpawLocalImportLogin",
    ),
    ("GET", "/api/v1/providers/{provider_id}", "getProvider"),
    ("PATCH", "/api/v1/providers/{provider_id}", "updateProvider"),
    ("DELETE", "/api/v1/providers/{provider_id}", "deleteProvider"),
    (
        "POST",
        "/api/v1/providers/{provider_id}/probe-cells/start",
        "startProviderProbeCells",
    ),
    (
        "GET",
        "/api/v1/providers/{provider_id}/probe-cells/status",
        "getProviderProbeCellsStatus",
    ),
    (
        "POST",
        "/api/v1/providers/{provider_id}/listed-models/import",
        "importListedProviderModels",
    ),
    (
        "PUT",
        "/api/v1/model-routing/credentials/{credential_id}/secret",
        "putCredentialSecret",
    ),
    (
        "POST",
        "/api/v1/model-routing/credentials/{credential_id}/secret/reveal",
        "revealCredentialSecret",
    ),
    (
        "POST",
        "/api/v1/model-routing/migration/plan",
        "planModelRoutingMigration",
    ),
    (
        "POST",
        "/api/v1/model-routing/migration/commit",
        "commitModelRoutingMigration",
    ),
)

_HTTP_METHODS = ("get", "post", "put", "patch", "delete")
_LOCAL_REF_PREFIX = "#/components/schemas/"
_EXTERNAL_DEF_PREFIX = "./model_routing_v2.schema.json#/$defs/"
_EXTERNAL_DOCUMENT_REF = "./model_routing_v2.schema.json"


class _UniqueKeyLoader(yaml.SafeLoader):
    """YAML loader that turns duplicate contract keys into a hard failure."""


def _construct_unique_mapping(
    loader: _UniqueKeyLoader,
    node: yaml.MappingNode,
    deep: bool = False,
) -> dict[Any, Any]:
    mapping: dict[Any, Any] = {}
    for key_node, value_node in node.value:
        key = loader.construct_object(key_node, deep=deep)
        if key in mapping:
            mark = key_node.start_mark
            raise ValueError(f"duplicate contract key {key!r} at line {mark.line + 1}")
        mapping[key] = loader.construct_object(value_node, deep=deep)
    return mapping


_UniqueKeyLoader.add_constructor(
    yaml.resolver.BaseResolver.DEFAULT_MAPPING_TAG,
    _construct_unique_mapping,
)


def _load_entity_schema() -> dict[str, Any]:
    with open(ENTITY_SCHEMA, encoding="utf-8") as handle:
        document = json.load(handle)
    if not isinstance(document, dict) or not isinstance(
        document.get("$defs"),
        dict,
    ):
        raise ValueError("model routing v2 entity schema must declare $defs")
    # The stored aggregate may contain private lifecycle metadata. The public
    # aggregate contract mirrors public_projection, not the storage document.
    document['properties'] = {name: spec for name, spec in document['properties'].items()
                              if not spec.get('x-tofu-private')}
    return document


def _referenced_local_schemas(node: Any, found: set[str]) -> None:
    if isinstance(node, dict):
        ref = node.get("$ref")
        if isinstance(ref, str) and ref.startswith(_LOCAL_REF_PREFIX):
            found.add(ref[len(_LOCAL_REF_PREFIX) :])
        for child in node.values():
            _referenced_local_schemas(child, found)
    elif isinstance(node, list):
        for child in node:
            _referenced_local_schemas(child, found)


def _inline_recipe_metadata(node: Any, properties: dict[str, Any]) -> Any:
    """Expand only reviewed recipe metadata; never fetch arbitrary schema refs."""
    if isinstance(node, dict):
        ref = node.get("$ref")
        if isinstance(ref, str) and ref.startswith(_RECIPE_PROPERTY_PREFIX):
            field = ref[len(_RECIPE_PROPERTY_PREFIX):]
            if field not in _RECIPE_METADATA_FIELDS or field not in properties:
                raise ValueError(f"unsupported template metadata reference {ref!r}")
            return copy.deepcopy(properties[field])
        return {key: _inline_recipe_metadata(value, properties) for key, value in node.items()}
    if isinstance(node, list):
        return [_inline_recipe_metadata(value, properties) for value in node]
    return node


def _load_contract() -> dict[str, Any]:
    with open(SOURCE, encoding="utf-8") as handle:
        document = yaml.load(handle, Loader=_UniqueKeyLoader)
    if not isinstance(document, dict):
        raise ValueError("API v1 model-routing contract must be an object")
    if document.get("openapi") != "3.1.0":
        raise ValueError("API v1 model-routing contract must use OpenAPI 3.1.0")
    if document.get("x-tofu-contract") != CONTRACT_ID:
        raise ValueError("unexpected API v1 model-routing contract id")
    if document.get("x-tofu-routes-blueprint") != ROUTES_BLUEPRINT:
        raise ValueError("unexpected x-tofu-routes-blueprint")

    with open(RECIPE_SCHEMA, encoding="utf-8") as handle:
        recipe_properties = json.load(handle)["properties"]
    document = _inline_recipe_metadata(document, recipe_properties)

    schemas = document.get("components", {}).get("schemas")
    if not isinstance(schemas, dict) or not schemas:
        raise ValueError("API v1 model-routing contract has no schemas")

    paths = document.get("paths")
    if not isinstance(paths, dict):
        raise ValueError("API v1 model-routing contract has no paths")
    actual_operations: list[tuple[str, str, str]] = []
    operation_specs: dict[str, dict[str, Any]] = {}
    for path, path_item in paths.items():
        if not isinstance(path, str) or not path.startswith("/api/v1/"):
            raise ValueError(f"contract path must be versioned v1: {path!r}")
        if not isinstance(path_item, dict):
            raise ValueError(f"path item {path!r} must be an object")
        unknown_methods = set(path_item) - set(_HTTP_METHODS)
        if unknown_methods:
            raise ValueError(
                f"{path!r} declares unsupported methods: "
                + ", ".join(sorted(unknown_methods))
            )
        for method in _HTTP_METHODS:
            operation = path_item.get(method)
            if operation is None:
                continue
            if not isinstance(operation, dict):
                raise ValueError(f"{method.upper()} {path} must be an object")
            operation_id = operation.get("operationId")
            if not isinstance(operation_id, str) or not operation_id:
                raise ValueError(f"{method.upper()} {path} has no operationId")
            actual_operations.append((method.upper(), path, operation_id))

            request_schema = None
            request_body = operation.get("requestBody")
            if request_body is not None:
                if (
                    not isinstance(request_body, dict)
                    or request_body.get("required") is not True
                ):
                    raise ValueError(
                        f"{method.upper()} {path} requestBody must be required"
                    )
                request_schema = _response_ref(
                    request_body,
                    context=f"{method.upper()} {path} request body",
                )
                if request_schema not in schemas:
                    raise ValueError(
                        f"{method.upper()} {path} request schema "
                        f"{request_schema!r} is not declared"
                    )

            responses = operation.get("responses")
            if not isinstance(responses, dict) or len(responses) != 1:
                raise ValueError(
                    f"{method.upper()} {path} must declare exactly one success response"
                )
            ((status, response),) = responses.items()
            if status not in ("200", "201"):
                raise ValueError(
                    f"{method.upper()} {path} success status must be 200 or 201"
                )
            response_schema = _response_ref(
                response,
                context=f"{method.upper()} {path} response",
            )
            if response_schema not in schemas:
                raise ValueError(
                    f"{method.upper()} {path} response schema "
                    f"{response_schema!r} is not declared"
                )
            operation_specs[operation_id] = {
                "method": method.upper(),
                "path": path,
                "request": request_schema,
                "response": response_schema,
                "success": int(status),
            }

    expected = sorted(EXPECTED_OPERATIONS)
    actual = sorted(actual_operations)
    if actual != expected:
        missing = sorted(set(expected) - set(actual))
        extra = sorted(set(actual) - set(expected))
        raise ValueError(
            "contract routes drifted from routes/api_v1/providers.py; "
            f"missing: {missing!r}, unexpected: {extra!r}"
        )

    entity_schema = _load_entity_schema()
    entity_defs = entity_schema["$defs"]
    for name, schema in schemas.items():
        _validate_external_refs(schema, entity_defs, context=name)

    reachable: set[str] = set()
    for spec in operation_specs.values():
        for schema_name in (spec["request"], spec["response"]):
            if schema_name is not None:
                reachable.add(schema_name)
    # Transitive reachability over local references.
    frontier = list(reachable)
    seen = set(frontier)
    while frontier:
        name = frontier.pop()
        found: set[str] = set()
        _referenced_local_schemas(schemas[name], found)
        for child in found:
            if child not in schemas:
                raise ValueError(
                    f"schema {name!r} references undeclared schema {child!r}"
                )
            if child not in seen:
                seen.add(child)
                frontier.append(child)
    dead = sorted(set(schemas) - seen)
    if dead:
        raise ValueError("unreferenced component schemas: " + ", ".join(dead))

    document["_operations"] = operation_specs
    document["_entity_schema"] = entity_schema
    return document


def _response_ref(holder: Any, *, context: str) -> str:
    if not isinstance(holder, dict):
        raise ValueError(f"{context} must be an object")
    schema = holder.get("content", {}).get("application/json", {}).get("schema")
    if not isinstance(schema, dict):
        raise ValueError(f"{context} must declare an application/json schema")
    ref = schema.get("$ref")
    if not isinstance(ref, str) or not ref.startswith(_LOCAL_REF_PREFIX):
        raise ValueError(f"{context} must reference a named component schema")
    return ref[len(_LOCAL_REF_PREFIX) :]


def _validate_external_refs(
    node: Any,
    entity_defs: dict[str, Any],
    *,
    context: str,
) -> None:
    if isinstance(node, dict):
        ref = node.get("$ref")
        if isinstance(ref, str):
            if ref == _EXTERNAL_DOCUMENT_REF:
                pass
            elif ref.startswith(_EXTERNAL_DEF_PREFIX):
                name = ref[len(_EXTERNAL_DEF_PREFIX) :]
                if name not in entity_defs:
                    raise ValueError(
                        f"{context} references unknown entity $def {name!r}"
                    )
            elif not ref.startswith(_LOCAL_REF_PREFIX):
                raise ValueError(f"{context} has unsupported $ref {ref!r}")
        for child in node.values():
            _validate_external_refs(child, entity_defs, context=context)
    elif isinstance(node, list):
        for child in node:
            _validate_external_refs(child, entity_defs, context=context)


def _validate_inference_defaults(document: dict[str, Any]) -> None:
    """Validate built-in inference profiles against the entity JSON Schema."""
    from jsonschema import Draft202012Validator

    with open(INFERENCE_DEFAULTS_SOURCE, encoding="utf-8") as handle:
        defaults = json.load(handle)
    validator = Draft202012Validator({
        "$ref": "#/$defs/inferenceProfile",
        "$defs": document["_entity_schema"]["$defs"],
    })
    for group in defaults["groups"]:
        for profile in (group["inference_profile"], *group.get("previous_profiles", [])):
            validator.validate(profile)


def _run_xtask(*extra_args: str) -> subprocess.CompletedProcess[str]:
    from serverctl_pkg.native_engine import resolve_cargo

    cargo, environment = resolve_cargo(os.environ, root=Path(ROOT))
    if cargo is None:
        raise RuntimeError(
            "the API v1 model-routing renderer needs Rust: no cargo found "
            "(set CARGO_HOME/RUSTUP_HOME in the environment or .env)"
        )
    command = [
        cargo, "run", "--quiet", "--locked",
        "--manifest-path", XTASK_MANIFEST, "--",
        "api-v1-model-routing", "--root", ROOT,
        *extra_args,
    ]
    return subprocess.run(
        command, cwd=ROOT, env=environment, capture_output=True, text=True, check=False,
    )


def render_inference_defaults(document: dict[str, Any]) -> str:
    """Validate inference defaults and render via tofu-xtask."""
    _validate_inference_defaults(document)
    extra = []
    if INFERENCE_DEFAULTS_SOURCE != _DEFAULT_INFERENCE_DEFAULTS_SOURCE:
        extra.extend(["--inference-defaults-source", INFERENCE_DEFAULTS_SOURCE])
    result = _run_xtask("--print-inference-defaults", *extra)
    if result.returncode != 0:
        raise RuntimeError(result.stderr.strip() or "tofu-xtask api-v1-model-routing failed")
    return result.stdout


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    document = _load_contract()
    _validate_inference_defaults(document)
    extra: list[str] = []
    if INFERENCE_DEFAULTS_SOURCE != _DEFAULT_INFERENCE_DEFAULTS_SOURCE:
        extra.extend(["--inference-defaults-source", INFERENCE_DEFAULTS_SOURCE])
    if PYTHON_OUTPUT != _DEFAULT_PYTHON_OUTPUT:
        extra.extend(["--python-output", PYTHON_OUTPUT])
    if TYPESCRIPT_OUTPUT != _DEFAULT_TYPESCRIPT_OUTPUT:
        extra.extend(["--typescript-output", TYPESCRIPT_OUTPUT])
    if INFERENCE_DEFAULTS_OUTPUT != _DEFAULT_INFERENCE_DEFAULTS_OUTPUT:
        extra.extend(["--inference-defaults-output", INFERENCE_DEFAULTS_OUTPUT])
    if args.check:
        extra.append("--check")
    result = _run_xtask(*extra)
    if result.stdout:
        sys.stdout.write(result.stdout)
    if result.stderr:
        sys.stderr.write(result.stderr)
    return result.returncode


if __name__ == "__main__":
    raise SystemExit(main())
