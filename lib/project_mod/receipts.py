"""Versioned project write facts shared by device writers and task consumers.

Path validation, receipt decoding, identity keys, and change merging are backed
by ``tofu-project-cli`` (``packages/tofu-project/src/workspace_meta.rs``).
"""
from __future__ import annotations

import json
import uuid
from functools import lru_cache
from pathlib import Path

from lib.project_mod import _rust_bridge


class FileReceiptError(ValueError):
    pass


@lru_cache(maxsize=1)
def contract():
    return json.loads((Path(__file__).resolve().parents[2]
                       / 'contracts/project_file_receipts_v1.schema.json').read_text())


def file_receipt_limit(name):
    return int(contract()['x-resource-limits'][name])


def relative_path(value):
    return _rust_bridge.call('receipt_relative_path', {'value': value})


def committed_file(path, action):
    return {'changeId': uuid.uuid4().hex, 'path': relative_path(path), 'action': action}


def wants_receipts(params):
    return type(params.get('file_receipts_version')) is int and params['file_receipts_version'] == 1


def write_result(params, output, files):
    if wants_receipts(params):
        return {'file_receipts_version': 1, 'output': output, 'file_changes': files}
    return output


def decode_write_receipts(result, requested_paths):
    return list(_rust_bridge.call('receipt_decode_write', {
        'result': result,
        'requested_paths': list(requested_paths),
        'max_files_per_command': file_receipt_limit('files_per_command'),
    }))


def bound_file_changes(files):
    capacity = file_receipt_limit('files_per_turn')
    return list(files[-capacity:]), len(files) > capacity


def file_change_identity(entry):
    return tuple(_rust_bridge.call('receipt_file_change_identity', {'entry': entry}))


def is_host_file_change(entry):
    return bool(_rust_bridge.call('receipt_is_host_file_change', {'entry': entry}))


def merge_file_changes(*groups):
    return list(_rust_bridge.call('receipt_merge_file_changes', {
        'groups': [list(g) for g in groups],
    }))
