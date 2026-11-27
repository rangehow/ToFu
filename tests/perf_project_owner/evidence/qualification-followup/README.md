# Follow-up qualification check receipts

These are **new static checks**, not the original measurement or its missing
receipt. They do not establish runtime behavior, historical source identity,
raw HTTP byte counts, or complete filesystem/native isolation.

- `check.stdout.txt` / `check.exit` / `check.stdout.sha256` are the first
  `sh tests/perf_project_owner/isolation/run_qualification.sh` invocation:
  **16 passed, 0 failed, 0 skipped, exit 0**. The runner uses `env -i`, a fresh
  scratch root, the socket-denying `fault_offline_runner.py`, and Python `-O`.
  The check verifies fixed historical hashes, stored sample fields, basic
  report markers, and that a synthetic tamper canary is rejected. It performs
  no application import or performance request.
- After the report's coverage table was updated, a second invocation is
  retained separately as `check-final.stdout.txt`, `check-final.exit`, and
  `check-final.stdout.sha256`; it does not overwrite the first receipt. A third
  invocation after the final frontend-provenance wording is retained as
  `check-delivery.stdout.txt`, `check-delivery.exit`, and
  `check-delivery.stdout.sha256`.
- `lint.stdout.txt` / `lint.exit` / `lint.stdout.sha256` retain the separate
  Ruff check of `verify_qualification.py` with `--isolated` under `env -i`
  and the same socket guard: **exit 0**.

All stdout files contain exact combined stdout/stderr. As with the earlier
verification, these command outputs do not themselves record their checkout
HEAD or bind complete source hashes; do not infer either from this receipt.
The scripts intentionally read only files in this synthetic assessment, but the
guard is not an OS filesystem sandbox and this is not proof of all native
accesses.
