# Interim independent observation of immutable fix blob 1625cf53

**Status: intermediate / not final.** The coordinator later reported a matcher-owner self-audit finding of a wildcard + dot-segment overblock regression (example `/*/..` matching `/else`) after this checkpoint, with a red test and another fix in progress. A later final SHA is required before any final pass/fail decision. This note deliberately does not call `1625cf53` final and does not retract any evidence from the old `9d768789` pin.

## Provenance and isolation

- Old audit pin: `9d7687896917306446133ab0c0bfd5d6a3703351`; canonical target `2fbd63736cb4f9e3e3c9871be9ad14ce8aa26037` is an ancestor.
- Intermediary immutable object: commit `1625cf53c86508a9f8eeddcdb7e3e87c9ed822a6`, described by the coordinator as the trailing-slash fix checkpoint; matcher function commit `b1f74146` was named in the earlier coordinator message.
- The active checkout remains detached at old `9d768789`; no `git checkout`, merge, production edit or concurrent-checkout write was performed. `tests/search/test_independent_ban_fix_blob_audit.py` reads `lib/search/url_blocklist.py` and `packages/tofu-search/tofu_search/generated_url_blocklist.py` from the immutable git object via `git show` and executes only the authority source in a private module namespace. It asserts the generated body matches the authority body from that same object.
- The test uses `.venv` runner on the old checkout's real `tofu_search.fetch.core`, replacing only `blocked_url` references in `fetch.core`/`fetch.utils` with the fixed blob matcher; all Requests transport is in-memory. Socket connect/connect_ex and `getaddrinfo` are patched to raise. No Chrome, real domain, credential or production settings are touched.

## What changed in the observed blob

`git diff 9d768789 1625cf53 -- lib/search/url_blocklist.py packages/tofu-search/tofu_search/generated_url_blocklist.py docs/contracts/TOOL_EXECUTION_POLICY.md`:

- `_entry_parts` now uses `.lstrip('/')` instead of `.strip('/')`, preserving an operator's trailing path separator (`lib/search/url_blocklist.py:157` at old pin; corresponding lines in the blob).
- `_segments_match` gains `require_separator`; `_path_matches` detects a terminal `/`, strips it for segment matching, and requires remaining path segments when all pattern segments are consumed. Glob trailing slash scope therefore also requires a separator.
- `same_blocklist_entry` benefits from the preserved scope and no longer collapses `/private/` and `/private`.
- The package generated mirror carries the same body and updated source SHA256; the independent dynamic blob test verifies body equality.
- Contract text adds directory-prefix examples and states that unblocking one trailing-slash scope does not remove the other.

## Interim dynamic result (PASS on my vectors; not a final verdict)

Command:

```sh
make test TESTS="tests/search/test_independent_ban_fix_blob_audit.py"
```

Result: `Verification passed: 1 files executed ... tree 23c42d45bf7d` (old pin's separate `make test` four-file check remains `tree 78447e6e1c29`).

Counts: 26 independent original/direct vectors, 15 newly synthesized trailing-separator/scope vectors, and 3 redirect vectors = **44 real fetch-entry decisions** through controlled in-memory Requests transport; each direct vector also checked matcher decisions on raw and prepared URL spellings. Empty-policy old-pin evidence and Settings partial-save red test are unchanged.

Among the 15 scope vectors on this blob:

- PASS: `/private/` does not block `/private-more`, `/privateness` or exact `/private`; it blocks `/private/`, `/private/secret.json`, `/private/a/b/...`, encoded slash `%2f` and repeated encoding `%252f`, raw `../` dot-segment rewrite, IDNA, pinned `:443`, and IPv6 equivalent.
- PASS: no-trailing-slash `/private` still blocks `/private-more`; glob `/*/private/` allows `/owner/private-more` and blocks `/owner/private/secret.json`; `same_blocklist_entry('/private/', '/private')` is false.
- PASS: all 26 older direct vectors and 3 redirect checks did not weaken forbidden-target blocking on the observed inputs; indeterminate spellings still had zero transport requests and the redirect guard stopped after one hop. The direct test maps product preflight diagnostics but checks zero transport as the security fact.
- UNKNOWN / later owner finding: matcher owner's wildcard + dot-segment overblock (example `/*/..` matching `/else`) was not in my vectors, so this intermediate PASS does not refute it. No final pass/fail can be assigned until the owner's final checkpoint SHA is provided and the additional red vectors are run against that exact blob.
- UNKNOWN: full suite, production process state, real browser, live server interpretation and subsequent canonical merge remain unverified. No online incident is claimed.

## Preserved old-pin evidence

- `tests/search/test_independent_ban_audit_regression.py`: 26 direct + 3 redirect cases with 81 real fetch-entry decisions; pinned `9d768789` trailing-slash overblock expected and reported.
- `tests/search/test_independent_ban_settings_partial_save.py`: real offline Quart scratch Settings partial-save ban-loss red test; remains independent of the matcher fix blob.
- `tests/search/test_independent_ban_audit_report.md`: old-pin full scope, browser nonempty-ban conservative refusal, hot-reload single-process boundary and limitations.

Checkpoint before this appended observation: `17361bbfccf2`; checkpoint on receiving the new request before git-object extraction: `511a4f57eea9`; checkpoint after this intermediate observation: `b30b7346db8d`. The active worktree after this appended test contains five new audit files under `tests/search/` and no production source changes.
