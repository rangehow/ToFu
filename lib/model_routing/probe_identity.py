"""Reconcile provider request names after a successful, owner-scoped probe.

Single-path pure-Rust authority via ``_rust_bridge``.
"""

from __future__ import annotations

from copy import deepcopy

from lib.model_routing._rust_bridge import call as _rust_call
from lib.model_routing._rust_bridge import sync_document_in_place as _sync_doc


def reconcile_probe_identities(document, bundle, cells):
    """Match successful pending supplies to unique existing catalog identities."""
    res = _rust_call(
        "reconcile_probe_identities",
        {"document": document, "bundle": bundle, "cells": list(cells)},
    )
    _sync_doc(document, res["document"])
    return int(res["count"])


def identity_probe_runner(repository, boundary, authority, bundle, *, runner):
    """Commit before publishing done; stale configuration fails its original CAS."""

    def execute(task, work, timeout):
        fresh_keys = {(row[0], row[3]) for row in work}

        def complete(snapshot):
            document = deepcopy(authority.document)
            cells = [
                cell
                for cell in snapshot["cells"].values()
                if (cell.get("key_idx"), cell.get("model_id")) in fresh_keys
            ]
            if reconcile_probe_identities(document, bundle, cells):
                repository.compare_and_swap(
                    boundary, document, expected_revision=authority.revision
                )

        return runner(task, work, timeout, on_complete=complete)

    return execute
