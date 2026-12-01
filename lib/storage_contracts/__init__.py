"""Backend-neutral contracts shared by the storage client and execution ports.

These modules define pure types, constants, value admission and thread-local
wait state only. They import no storage authority, execution runtime, route or
browser owner, so both ``lib.storage`` and ``lib.agent_core`` can depend on
them without creating an upward layer edge. The historical
``lib.agent_core.storage_*`` / ``lib.agent_core.model_context_revision`` /
``lib.agent_core.tool_errors`` paths re-export the same objects.
"""
