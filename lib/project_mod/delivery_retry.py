"""Condition-based retry evidence for the existing durable delivery queue.

Pure evidence helpers (``input_fingerprint``, ``retry_evidence``,
``conflicted_paths``) execute in pure Rust (``packages/tofu-project``).
"""
from __future__ import annotations

from lib.project_mod import _rust_bridge

MAX_CONFLICT_PATHS = 64
MAX_CONFLICT_PATH_BYTES = 4096


def input_fingerprint(*, baseline, checkpoint, branch, source_tree, command, gate_options):
    return _rust_bridge.call('delivery_input_fingerprint', {
        'baseline': baseline,
        'checkpoint': checkpoint,
        'branch': branch,
        'source_tree': source_tree,
        'command': command,
        'gate_options': gate_options,
    })


def retry_evidence(condition, fingerprint, baseline, checkpoint, source, paths=()):
    return _rust_bridge.call('delivery_retry_evidence', {
        'condition': condition,
        'fingerprint': fingerprint,
        'baseline': baseline,
        'checkpoint': checkpoint,
        'source': source,
        'paths': list(paths),
    })


def conflicted_paths(unmerged_index):
    return _rust_bridge.call('delivery_conflicted_paths', {
        'unmerged_index': unmerged_index,
    })


def prepare_conflict_repair(row, receipt):
    """Build a scoped proposal from immutable registered repair bytes."""
    import contextlib
    from pathlib import Path
    import tempfile
    from lib import integration_control as ic

    retry = receipt.get('retry') or {}
    checkpoint = row.get('checkpoint_sha')
    previous_repair = receipt.get('repair') or {}
    previous_checkpoint = previous_repair.get('registeredCheckpointSha') or retry.get('checkpointSha')
    if ((retry.get('condition') != 'conflict_inputs_changed' and not previous_repair)
            or not checkpoint or checkpoint == previous_checkpoint):
        return previous_repair or None
    baseline = (row.get('origin') or {}).get('sourceSnapshot')
    source = retry.get('sourceSha') or previous_repair['baselineSha']
    root = Path(row['project_root'])
    paths = [path for path in ic._git(root, ['diff', '--name-only', '-z', baseline,
                                           previous_checkpoint], check=True).stdout.split('\0') if path]
    repair_paths = [path for path in ic._git(root, ['diff', '--name-only', '-z',
                                                  previous_checkpoint, checkpoint],
                                            check=True).stdout.split('\0') if path]
    if set(repair_paths) - set(paths):
        raise ic.IntegrationError('Conflict repair changed paths outside the original task delta; create new owned work')
    patch = ic._git(root, ['--literal-pathspecs', 'diff', '--binary', '--full-index', '--no-ext-diff',
                          '--no-textconv', source, checkpoint, '--', *paths], check=True, binary=True).stdout
    with tempfile.TemporaryDirectory(prefix='delivery-repair-',
                                     dir=str(ic._checkout_root(root, source))) as directory:
        patch_path = Path(directory) / 'repair.patch'
        patch_path.write_bytes(patch)
        scratch = Path(directory) / 'proposal'
        ic._git(root, ['worktree', 'add', '--detach', str(scratch), source], timeout=90, check=True)
        try:
            if patch:
                ic._git(scratch, ['apply', '--binary', '--whitespace=nowarn', str(patch_path)], check=True)
            target = ic._alternate_index_checkpoint(scratch, source, row['task_id'])
        finally:
            with contextlib.suppress(Exception):
                ic._remove_controlled_worktree(root, scratch)
    return dict(originalBaselineSha=baseline, registeredCheckpointSha=checkpoint,
                baselineSha=source, checkpointSha=target)


def pin_receipt(root, ref, target, persist):
    """Replace one evidence anchor with rollback on failed durable admission."""
    from lib import integration_control as ic

    previous = ic._rev(root, ref)
    ic._git(root, ['update-ref', ref, target, previous], check=True)
    try:
        return persist()
    except BaseException:
        restore = (['update-ref', ref, previous, target] if previous
                   else ['update-ref', '-d', ref, target])
        ic._git(root, restore, check=True)
        raise
