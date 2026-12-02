# AGENTS.md — packages/tofu-event-log

PyO3 owner for the durable task-event read/decode path of
`lib/tasks_pkg/event_log.py`.

- `read_event_rows` pages `event.list` through the application storage client,
  advances the durable cursor, filters unreadable envelopes through the Python
  `check_event_readable` authority, and returns `{event_id, payload}` rows.
- Python keeps the storage client, logger, `EventFormatError` propagation and
  the `_python_read_events` oracle.
- Build with `maturin build --release --features python`; the abi3 wheel is
  installed by `.github/workflows/native-python-extensions.yml`.
