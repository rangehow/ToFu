# Search-prefetch audit replay on canonical — 2026-11-27

## Preserved immutable checkpoint

The earlier audit checkpoint is unchanged and remains the source of the full
prior evidence:

```text
d912dd6f572be807b16d87399e85f85755b75ab9
tree 5f23ff9b036c3e12f470749c3a0f208a8fe57979
```

Its reports and original/follow-up test files are retained there, including
the final candidate `284438e8...`, the 14-case result, the 153-case author/
project-dispatch run, the 106 owner-identity tests, the old fixture
`39 passed / 4 xfailed`, and the residual unbound-receipt red test. This
checkpoint is not rewritten or amended. In particular, the final report at
that checkpoint has SHA-256
`31ebaaaa9ef51329986ba1ee102dd3558cf62d21351573dfe4b2bfc16a8b933f`
(`git show d912dd6f...:docs/evidence/search-prefetch-final-candidate-review-20261127.md`).

## Latest canonical pin

```text
HEAD 614030faa08bfdf7717c57e79361745e781c46c0
```

The author's 14-case test is already canonical and was not edited:

| Path | Canonical blob |
|---|---|
| `tests/tasks_pkg/test_prefetch_owner_authorization_audit.py` | `34116e908ad3da298f5693df65edbaf785148e35` |
| `tests/tasks_pkg/test_web_search_pipeline_audit_fixture.py` | `e1da8c23fcda17929ff275b54fae10bcdacde48f` |
| `lib/tasks_pkg/tool_dispatch/_prefetch.py` | `7816ee2ba3db8a4c75a67879b3250f890fdde47e` |
| `lib/tasks_pkg/streaming_tool_executor.py` | `2548f9c7df023ee065c8e27508f47891e609b6e7` |

No product source or author test was modified by this replay.

## Explicit non-pytest audit vector

The unsupported owner+principal tamper is no longer a pytest test. It is an
explicitly invoked evidence script:

`tests/evidence/prefetch_authorization_audit_vector.py`

The file is deliberately not named `test_*.py`; `pytest --collect-only
tests/evidence` reports **0 items**.

### Default green vectors

```text
PYTHONPATH=$PWD .venv/bin/python3 -m tests.evidence.prefetch_authorization_audit_vector
```

Observed (`EXIT=0`, `GREEN_OK`):

| Case | Prefetch | Formal | Result |
|---|---:|---:|---|
| Real `_handle_approval`, same owner | 1 | 0 | `done`, `source=prefetch` |
| Attended denial | 0 | 0 | `rejected`, `User rejected` |
| Receipt revoked, formal denial | 0 | 0 | `rejected`, `User rejected` |
| Custom `write_names` classification | 0 | 1 | `done`, `source=None` |
| Stop after completed prefetch | 1 | 0 | `aborted`, no refetch |
| `abort_event` before callback | 0 | 0 | `aborted` |

The script installs a socket/DNS guard before any case and uses only the
synthetic fake provider and canonical harness.

### Explicit negative control

```text
PYTHONPATH=$PWD .venv/bin/python3 -m tests.evidence.prefetch_authorization_audit_vector --negative-control
```

Observed (expected red):

```text
NEGATIVE_CONTROL_OBSERVED (1, 1, 'done', 'prefetch', ['ok'])
NEGATIVE_CONTROL_RED (expected, unsupported owner+principal tamper)
EXIT=1
```

The red condition is unchanged: after a real approval receipt for owner 1,
the vector manually changes both `_userId` and `_principalContext` to owner 2;
the old receipt allows one provider call and `source=prefetch`. This is an
unsupported in-process tamper state, not a supported owner transition or a
deployed/online vulnerability. The receipt remains unbound to its approving
owner; this limitation is not removed or weakened.

## Owner identity evidence on canonical

The four actual owner identity test groups were rerun on canonical with
external network blocked:

```text
tests/tasks_pkg/test_manager_task_readopt.py
tests/tasks_pkg/test_task_owner.py
tests/conversation/test_execution_identity.py
tests/tasks_pkg/test_conversation_worker_binding.py
# 106 passed, EXTERNAL_NETWORK_BLOCKED=0
```

The relevant boundaries remain:

- `manager/_registry.py:38-57` — positive owner and principal.owner == `_userId`;
- `agent_core/task_runtime.py:399-431` — `create` principal/user_id mismatch
  refusal; `:722-750` — `adopt` ownerless/mismatch refusal;
- `conversation_sync/execution_identity.py:62-86,114-165` — owner/tenant/scope
  and accepted-envelope equality;
- `tasks_pkg/worker_binding.py` — claim/task/child principal equality;
- `project_dispatch/admission.py:595-600` — accepted `_turnOwnerUserId` must
  equal the grant owner.

No supported production path was found that changes an existing task's
`_userId`/`_principalContext` to another owner. The negative control requires
directly doing both, bypassing those boundaries. This does not prove arbitrary
process-local mutation is impossible; it is intentionally kept as a red
evidence vector, not promoted to a normal test or a production claim.

## Canonical default results

```text
$ pytest -q tests/tasks_pkg/test_prefetch_owner_authorization_audit.py
14 collected, 14 passed

$ pytest -q -rx tests/tasks_pkg/test_web_search_pipeline_audit_fixture.py
43 collected, 39 passed, 4 xfailed
```

The 4 retained xfails remain the same independent issues: partial-failure
cache replay (serial/stream), changed-owner argument-addressed cache, and
page-preview cache crossing synthetic owner bindings. Neither the author 14
tests nor the old fixture was edited.

## Limits

- Fetch argument-cache ownership remains an independent uncovered risk; this
  replay does not treat it as evidence for owner validation.
- No real provider, browser, personal data, or external network was used.
- The service was not started; real online impact remains unknown.
- The candidate/audit findings are source and synthetic-fixture evidence only,
  not a historical-session root-cause or deployment claim.

## Commands

```text
PYTHONPATH=$PWD .venv/bin/python3 -m pytest --collect-only -q \
  tests/tasks_pkg/test_prefetch_owner_authorization_audit.py tests/evidence
# 14 collected; evidence script contributes 0

PYTHONPATH=$PWD .venv/bin/python3 -m pytest --collect-only -q tests/evidence
# no tests collected (0)

PYTHONPATH=$PWD .venv/bin/python3 -m tests.evidence.prefetch_authorization_audit_vector
# GREEN_OK, EXIT=0

PYTHONPATH=$PWD .venv/bin/python3 -m tests.evidence.prefetch_authorization_audit_vector --negative-control
# NEGATIVE_CONTROL_RED, EXIT=1 (expected)
```
