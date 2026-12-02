"""Project background-command guidance from the live executable catalog (pure-Rust backed)."""
from __future__ import annotations

from typing import Any

from lib.tools import _rust_bridge as _bridge
from lib.tools.contracts import tool_schema_name  # noqa: F401
from lib.tools.poll import AUTO_BACKGROUND_AFTER_S, POLL_WAIT_CAP_S  # noqa: F401

RUN_COMMAND_STOP = (
    'runs until it finishes, the user stops it, or you stop a '
    'backgrounded one with `kill`.')
RUN_COMMAND_HANDOFF = (
    f'A command still running after {AUTO_BACKGROUND_AFTER_S} s, or when a new '
    'message arrives, moves to the background and returns a `bg_*` handle; '
    'results arrive automatically. ')


def result_controls(catalog: Any) -> frozenset[str]:
    """The background controls (``poll``/``kill``) the live catalog authorizes."""
    return frozenset(
        _bridge.call(
            'result_controls',
            {'catalog': list(catalog) if isinstance(catalog, (list, tuple)) else []},
            sanitize=True,
        )
    )


def background_command_guidance(*, authority_catalog: Any, delivery: str,
                                outlives_run: bool = False,
                                ends_with_response: bool = False) -> str:
    """Render a receipt using current task authority, not its launch snapshot."""
    return str(
        _bridge.call(
            'background_command_guidance',
            {
                'authority_catalog': list(authority_catalog)
                if isinstance(authority_catalog, (list, tuple)) else [],
                'delivery': str(delivery),
                'outlives_run': bool(outlives_run),
                'ends_with_response': bool(ends_with_response),
            },
            sanitize=True,
        )
    )


def background_wait_cap_advice(command_id: str, *, delivery: str) -> str:
    """Advice after a capped wait on a command that is still running."""
    return str(
        _bridge.call(
            'background_wait_cap_advice',
            {'command_id': str(command_id), 'delivery': str(delivery)},
        )
    )


def project_leaf_worker_tools(
    tools: list[dict[str, Any]] | None,
) -> list[dict[str, Any]]:
    """Describe poll/kill for a leaf worker: only the bg_* commands it started."""
    return list(_bridge.call('project_leaf_worker_tools', {'tools': list(tools or ())}, sanitize=True))


def project_leaf_worker_documents(documents_by_name: Any) -> Any:
    """Apply the same projection to contract documents (search and help text)."""
    if not isinstance(documents_by_name, dict):
        return documents_by_name
    return dict(
        _bridge.call(
            'project_leaf_worker_documents',
            {'documents_by_name': documents_by_name},
            sanitize=True,
        )
    )


def project_no_saved_conversation_tools(
    tools: list[dict[str, Any]] | None,
) -> list[dict[str, Any]]:
    """Describe command tools for a request without a saved conversation."""
    return list(
        _bridge.call(
            'project_no_saved_conversation_tools',
            {'tools': list(tools or ())},
            sanitize=True,
        )
    )


def project_run_completion_tools(
    tools: list[dict[str, Any]] | None,
) -> list[dict[str, Any]]:
    """Describe command tools for a root task without a saved conversation."""
    return list(
        _bridge.call(
            'project_run_completion_tools',
            {'tools': list(tools or ())},
            sanitize=True,
        )
    )


def project_pull_only_completion_tools(
    tools: list[dict[str, Any]] | None,
) -> list[dict[str, Any]]:
    """Describe command tools for a task whose completions are never pushed to it."""
    return list(
        _bridge.call(
            'project_pull_only_completion_tools',
            {'tools': list(tools or ())},
            sanitize=True,
        )
    )


def project_pull_only_completion_documents(documents_by_name: Any) -> Any:
    """Apply the same projection to contract documents (search and help text)."""
    if not isinstance(documents_by_name, dict):
        return documents_by_name
    return dict(
        _bridge.call(
            'project_pull_only_completion_documents',
            {'documents_by_name': documents_by_name},
            sanitize=True,
        )
    )


def project_background_tool_guidance(
    tools: list[dict[str, Any]] | None, *, authority_catalog: Any,
) -> list[dict[str, Any]]:
    """Copy only run_command prose when the task lacks canonical controls."""
    return list(
        _bridge.call(
            'project_background_tool_guidance',
            {
                'tools': list(tools or ()),
                'authority_catalog': list(authority_catalog)
                if isinstance(authority_catalog, (list, tuple)) else [],
            },
            sanitize=True,
        )
    )


def project_background_search_document(
    document: dict[str, Any], *, authority_catalog: Any,
) -> dict[str, Any]:
    """Project discovery help without changing the execution contract owner."""
    return dict(
        _bridge.call(
            'project_background_search_document',
            {
                'document': document,
                'authority_catalog': list(authority_catalog)
                if isinstance(authority_catalog, (list, tuple)) else [],
            },
            sanitize=True,
        )
    )
