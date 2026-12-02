"""Undo capability for canonical file changes; shared by projection and commands.

Local task history owns undo. External project receipts expose committed facts
but do not grant the local history gateway authority over a remote filesystem.
"""

try:
    import tofu_turn_lifecycle as _native
except ImportError:  # source checkout / pure install: Python oracle below.
    _native = None


def _python_local_undo_available(files, *, truncated=False):
    from lib.project_mod.receipts import is_host_file_change
    return bool(files) and not truncated and all(
        is_host_file_change(row) and row.get('undoAvailable') is not False
        for row in files)


def local_undo_available(files, *, truncated=False):
    if _native is not None:
        return _native.local_undo_available(files, bool(truncated))
    return _python_local_undo_available(files, truncated=truncated)
