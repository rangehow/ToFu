"""Host-side application of the ``search.skip_domains`` URL blocklist (operator bans).

Responsibility: the single refusal message the browser tools and the
pre-tool hook return when a tool call names a blocked URL. The matching rule
lives in :mod:`lib.search.url_blocklist`; the tofu-search package uses its generated
copy, so server-side fetches, browser navigation and shell transfers cannot
disagree about one URL.

Entry points: :func:`blocked_url_message`, :func:`blocked_text_message`,
:func:`url_argument_blocklist_hook` (registered by ``tool_hooks``).
Dependencies: ``lib`` (the saved setting), ``lib.search.url_blocklist``;
refusal display lazily uses the browser URL/credential projection.
"""

from __future__ import annotations

from lib.search import _rust_cli as _rc


def _entries():
    import lib
    return getattr(lib, 'SKIP_DOMAINS', ()) or ()


def blocked_url_message(url: str, *, owner_user_id=None) -> str | None:
    """Match the original URL via Rust; project only the returned refusal text."""
    if not isinstance(url, str):
        return None
    entry = _rc.call('safety', {
        'action': 'blocked_url',
        'url': url,
        'entries': [str(e) for e in _entries()],
    })
    if entry is None:
        return None
    return _format_blocked_url(url, entry, owner_user_id=owner_user_id)


def _format_blocked_url(url, entry, *, owner_user_id=None):
    from lib.browser.presentation import BrowserPresentation
    presentation = BrowserPresentation(owner_user_id)
    shown_entry = presentation.text(entry)
    shown_url = presentation.url(url)
    # The shell URL tokenizer may stop inside an otherwise known credential;
    # a partial value cannot be recognized by an exact-value redactor. A
    # refusal needs its host/path and rule, not replayable query arguments.
    head, query, _tail = shown_url.partition('?')
    if query:
        shown_url = head + '?[query withheld]'
    return (
        f'Error: URL blocked by the search.skip_domains setting (entry {shown_entry!r}): {shown_url}\n'
        'The operator configured this source as off-limits for Tofu\'s web tools; '
        'do not fetch it by another transport either. Remove the entry in '
        'Settings → Search if the block is unintended. Work without it, or use '
        'a different, unblocked source.'
    )


def _first_blocked_url(text):
    hit = _rc.call('host_search', {
        'action': 'find_first_blocked_url',
        'text': text or '',
        'entries': [str(e) for e in _entries()],
    })
    return (hit[0], hit[1]) if hit else None


def blocked_text_message(text: str, *, owner_user_id=None) -> str | None:
    """Refusal for the first blocked absolute URL appearing in free text."""
    blocked = _first_blocked_url(text)
    return (_format_blocked_url(*blocked, owner_user_id=owner_user_id)
            if blocked is not None else None)


def url_argument_blocklist_hook(tool_name: str, args: dict, task: dict):
    """Pre-tool hook: refuse tool calls whose arguments name a banned URL.

    Covers the paths a fetch-only gate misses: ``run_command`` (curl, wget,
    ``python -c urlopen``, ``git clone``) and the browser tools that navigate
    rather than read. An absolute URL anywhere in a command counts: the hook
    cannot tell a transfer from a mention (``echo``, a commit message, a
    string handed to a parser), which is acceptable only because every entry
    is an operator ban — fetch-quality skips never reach this list
    (:mod:`lib.search.saved_domain_lists`). A command that merely mentions a
    host name is not refused, so local files and directory names keep working.
    """
    if tool_name not in _GUARDED_TOOLS:
        return None
    from lib.llm.llm_errors import AbortedError
    try:
        text = ' '.join(str(args.get(key) or '') for key in _GUARDED_TOOLS[tool_name])
        blocked = _first_blocked_url(text)  # match exactly once on the original
    except AbortedError:
        raise
    except Exception:
        # Safety enforcement, not an optional observer: unreadable policy is
        # never permission, and a parser/configuration error is not echoed.
        from lib.tasks_pkg.tool_hooks import HookResult
        return HookResult(
            action='block',
            message=('Tool blocked: the URL safety policy could not be evaluated. '
                     'The tool was not executed.'),
            additional_context=(
                'The search.skip_domains policy is unreadable or could not be '
                'evaluated. Do not retry the identical call until the policy is '
                'readable; independent unblocked work may continue.'),
        )
    if blocked is None:
        return None
    try:
        from lib.browser.presentation import task_browser_presentation_scope
        from lib.tasks_pkg.manager import task_user_id
        with task_browser_presentation_scope(task):
            refusal = _format_blocked_url(*blocked, owner_user_id=task_user_id(task))
    except AbortedError:
        raise
    except Exception:
        # The ban remains in force even if its display identity cannot be
        # proven. Do not echo any part of the untrusted input in that case.
        refusal = ('Error: URL blocked by the search.skip_domains setting; '
                   'source details withheld because display protection is unavailable.')
    from lib.tasks_pkg.tool_hooks import HookResult
    return HookResult(action='block', message=refusal,
                      additional_context=(
                          'Re-issue without the blocked URL; other internet '
                          'access and the rest of this command\'s work are '
                          'unaffected. Do not retry the identical call.'))


_GUARDED_TOOLS = {
    'run_command': ('command',),
    'browser_navigate': ('url',),
    'browser_preview_page': ('url',),
    'browser_research_page': ('url',),
    'browser_read_page': ('url',),
    'fetch_url': ('url', 'urls'),
    'browser_download_url_to_server': ('url',),
}


__all__ = ['blocked_text_message', 'blocked_url_message', 'url_argument_blocklist_hook']
