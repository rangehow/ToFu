"""The storage layer must never import or load the execution layer.

These tests pin both directions of the gate: a new direct import fails, a new
transitive load-time edge fails, and the real tree stays clean. The registry
of deliberate runtime seams is asserted to carry a reason, so an exception
cannot be added silently.
"""

from __future__ import annotations

from pathlib import Path

import pytest

from scripts import check_architecture as architecture

pytestmark = pytest.mark.unit

ROOT = Path(__file__).resolve().parents[2]


def _write(root: Path, relative: str, source: str) -> Path:
    path = root / relative
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(source, encoding="utf-8")
    return path


def _synthetic_tree(tmp_path: Path) -> Path:
    _write(tmp_path, "lib/__init__.py", "")
    _write(tmp_path, "lib/agent_core/__init__.py", "")
    _write(tmp_path, "lib/agent_core/failures.py",
           "class StorageError(Exception):\n    pass\n")
    _write(tmp_path, "lib/storage/__init__.py", "")
    _write(tmp_path, "lib/contracts/__init__.py", "")
    _write(tmp_path, "lib/contracts/errors.py",
           "from lib.agent_core.failures import StorageError\n")
    return tmp_path


def test_real_storage_layer_has_no_unapproved_execution_edges():
    violations = architecture.storage_execution_boundary_violations()
    assert violations == []


def test_approved_exceptions_are_registered_with_a_reason():
    for edge, approval in architecture._STORAGE_RUNTIME_APPROVED_EDGES.items():
        assert isinstance(edge, tuple) and len(edge) == 2, edge
        assert all(isinstance(part, str) and part for part in edge), edge
        reason, allowed = approval
        assert isinstance(reason, str) and reason, edge
        assert isinstance(allowed, frozenset), edge
        assert all(isinstance(module, str) and module for module in allowed), edge
    assert (
        "lib.storage_authority_sql.operations_pkg._archives",
        "lib.storage_authority_sql.operations_pkg._invocations",
    ) in architecture._STORAGE_RUNTIME_APPROVED_EDGES


def test_new_direct_storage_import_of_execution_fails(tmp_path):
    root = _synthetic_tree(tmp_path)
    _write(root, "lib/storage/errors.py",
           "from lib.agent_core.failures import StorageError\n")
    violations = architecture.storage_execution_boundary_violations(
        root=root, load_roots=(), lazy_entry=None)
    assert len(violations) == 1
    assert "lib.storage.errors" in violations[0]
    assert "lib.agent_core.failures" in violations[0]


def test_new_indirect_storage_edge_fails(tmp_path):
    root = _synthetic_tree(tmp_path)
    _write(root, "lib/storage/errors.py",
           "from lib.contracts.errors import StorageError\n")
    violations = architecture.storage_execution_boundary_violations(
        root=root, load_roots=(), lazy_entry=None)
    assert len(violations) == 1
    assert "lib.storage.errors" in violations[0]
    assert "lib.contracts.errors" in violations[0]
    assert "lib.agent_core.failures" in violations[0]


def test_new_load_time_storage_edge_fails(tmp_path):
    root = _synthetic_tree(tmp_path)
    _write(root, "lib/storage/__init__.py",
           "from lib.storage.errors import StorageError\n")
    _write(root, "lib/storage/errors.py",
           "from lib.contracts.errors import StorageError\n")
    violations = architecture.storage_execution_boundary_violations(
        root=root, storage_roots=(), lazy_entry=None)
    assert any("lib.storage eagerly reaches execution" in item
               for item in violations), violations


def test_archive_lazy_import_into_execution_fails(tmp_path):
    root = _synthetic_tree(tmp_path)
    _write(root, "lib/storage_authority_sql/__init__.py", "")
    _write(root, "lib/storage_authority_sql/operations_pkg/__init__.py", "")
    _write(root, "lib/storage_authority_sql/operations_pkg/_turns_core.py",
           "from lib.agent_core.failures import StorageError\n")
    _write(root, "lib/storage_authority_sql/operations_pkg/_archives.py",
           "def archive(session):\n"
           "    from ._turns_core import marker\n"
           "    return marker(session)\n")
    entry = "lib.storage_authority_sql.operations_pkg._archives"
    violations = architecture.storage_execution_boundary_violations(
        root=root, storage_roots=(), load_roots=(), lazy_entry=entry)
    assert len(violations) == 1
    assert entry in violations[0]
    assert "_turns_core" in violations[0]


def test_archive_neutral_leaf_passes(tmp_path):
    root = _synthetic_tree(tmp_path)
    _write(root, "lib/storage_authority_sql/__init__.py", "")
    _write(root, "lib/storage_authority_sql/operations_pkg/__init__.py", "")
    _write(root, "lib/storage_authority_sql/operations_pkg/_outbox.py",
           "def marker(session):\n    return 'ok'\n")
    _write(root, "lib/storage_authority_sql/operations_pkg/_archives.py",
           "def archive(session):\n"
           "    from ._outbox import marker\n"
           "    return marker(session)\n")
    entry = "lib.storage_authority_sql.operations_pkg._archives"
    assert architecture.storage_execution_boundary_violations(
        root=root, storage_roots=(), load_roots=(), lazy_entry=entry) == []


def test_approved_edge_is_honored(tmp_path):
    root = _synthetic_tree(tmp_path)
    _write(root, "lib/storage/errors.py",
           "from lib.contracts.errors import StorageError\n")
    approved = {
        ("lib.storage.errors", "lib.contracts.errors"): (
            "synthetic approval", frozenset({"lib.agent_core.failures"}),
        ),
    }
    assert architecture.storage_execution_boundary_violations(
        root=root, load_roots=(), lazy_entry=None,
        approved_edges=approved) == []


def test_approved_edge_still_rejects_a_new_execution_target(tmp_path):
    root = _synthetic_tree(tmp_path)
    _write(root, "lib/agent_core/other.py", "VALUE = 1\n")
    _write(root, "lib/storage/errors.py",
           "from lib.contracts.errors import StorageError\n")
    _write(root, "lib/contracts/errors.py",
           "from lib.agent_core.failures import StorageError\n"
           "from lib.agent_core.other import VALUE\n")
    approved = {
        ("lib.storage.errors", "lib.contracts.errors"): (
            "synthetic approval", frozenset({"lib.agent_core.failures"}),
        ),
    }
    violations = architecture.storage_execution_boundary_violations(
        root=root, load_roots=(), lazy_entry=None,
        approved_edges=approved)
    assert len(violations) == 1
    assert "lib.agent_core.other" in violations[0]
