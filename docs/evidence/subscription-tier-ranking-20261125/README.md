# Subscription tier ranking screenshots

Captured from `tests/frontend/test_settings_subscription_directory_browser.py`
on 2026-11-25 with a synthetic server projection:

```sh
.venv/bin/python3 -m pytest -p no:napari \
  tests/frontend/test_settings_subscription_directory_browser.py -m visual \
  --tb=short -q --basetemp=/tmp/tofu-tier-shots
```

The OpenCode Go fixture lists Go ($10), Go Plus ($40) and Go Teams ($20/member)
with 2 connected accounts and 1.2M local tokens.

- `before-1280.png` / `before-390.png`: OpenCode Go is unranked and the row asks
  the owner to select the purchased tier.
- `after-1280.png` / `after-390.png`: after selecting Go Plus, OpenCode Go
  enters the ranking at $64.80/1M tokens, and the row states the full
  calculation with the official source and check date.

The browser test also clears the selection and asserts that OpenCode Go returns
to the unranked group.
