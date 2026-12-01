"""Compatibility export for the neutral tool assembly failure type.

The single definition is :mod:`lib.storage_contracts.tool_errors`; this
historical execution path re-exports the same class.
"""

from lib.storage_contracts.tool_errors import MCPDeclarationError

__all__ = ['MCPDeclarationError']
