"""Prefetch corpus listing from the resident memory listing."""
from __future__ import annotations


def list_prefetch_corpus(project_path, extra_paths, details=None):
    from lib.memory.storage import resident_eligible_memories
    return resident_eligible_memories(project_path, extra_paths=extra_paths, details=details)


__all__ = ['list_prefetch_corpus']
