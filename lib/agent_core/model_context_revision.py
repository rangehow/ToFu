"""Compatibility export for the neutral model-context revision contract.

The single definition is :mod:`lib.storage_contracts.model_context_revision`;
this historical execution path re-exports the same function.
"""

from lib.storage_contracts.model_context_revision import model_context_revision

__all__ = ['model_context_revision']
