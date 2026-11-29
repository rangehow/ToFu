# Follow-up offline verification receipt

This directory is a **new** invocation, not the original undelivered
`verify_saved.sh` tool receipt and not a new performance measurement.

- Script: `sh tests/perf_project_owner/isolation/verify_saved.sh`; the enclosing
  shell redirected both stdout and stderr to `verify-saved.stdout.txt`, saved
  `$?` in `verify-saved.exit`, and exited with that value. The saved exit is
  **0**. The text is the exact combined output, without terminal-blank-line
  normalization; its SHA-256 is in `verify-saved.stdout.sha256`.
- The author reported output-file modification time 2026-11-27 22:11:16 +0800;
  the original file metadata was not preserved in this delivery, and this was
  not an independently recorded start time.
- The author reported follow-up checkout HEAD
  `032325d74a543bb2047a75e6e37ab4153f4e51c8`, with assessment files restored
  from `3c826f5a34ca715a918974481ad597840d37e1f5`. The retained stdout does
  not record its executing checkout HEAD, so that HEAD is **unknown**. Its
  `app_git_head` is copied from the sample's reported app HEAD
  `9f88ca2167fcd5dec94e27e1cb4f320a449102f9`, not the verifier's HEAD.
- The following script SHA-256s were separately author-reported; the retained
  stdout does not independently bind them to the executing process:
  `verify_saved.sh`
  `7d9a8d010edacbeb925681f5863061335f1c4170d52f1cb7e498bcaf15fafc2a`;
  `verify_record.py` `bab380b884ac3b11e358392082af84c79f01ab868c7cb093af0b3c01fa075ee4`;
  `check_trace.py` `7c601428aa002f360b156fdc79ef69f9e56d1dfbd824d008055d9ce46cd6fc7a`;
  `verify_frontend_trace.py` `c043fa8afd7644f364f7478bae52a1ac13c97d6b59e07814991754cbc1a8a4a8`.
- The script runs its Python parsers with `env -i`, scratch HOME/XDG/TMP and
  `fault_offline_runner.py` socket restrictions; its shell also performs local
  `gzip`, `sha256sum` and `cmp` operations. It verifies the saved sample
  summaries, selected source/harness hashes, retained raw frontend output
  hashes and network traces. It is neither an original-run receipt nor a
  certification of complete runtime, native-code or filesystem isolation.

See [`../../backend_current.annotation.md`](../../backend_current.annotation.md)
for the immutable raw sample hashes and the precise verification limitations.
