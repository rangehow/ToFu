# Install Tofu with a coding agent

Use this procedure when the user asks you to install Tofu on Linux or macOS.
Choose the requested destination. Installations can use a provider configured
later in **Settings → Providers**.

The installer prefers a verified prebuilt runtime bundle. Prebuilt installs
need only `curl` (or `wget`), `tar` and a SHA-256 tool. A source fallback needs
Git, Cargo, Rust, make, a C compiler, Node 22.12+/24+/26+, npm and Chromium.
The [install guide](INSTALL.md) describes the requirements and the
`TOFU_CHROMIUM` setting for a browser outside PATH. Report a missing tool
before running the installation only when a source build is about to run.

For a new install, fetch the installer and use an empty destination; it
downloads the platform bundle or clones/builds the source:

```bash
receipt_dir="$(mktemp -d "${TMPDIR:-/tmp}/tofu-install.XXXXXXXX")"
curl -fsSL https://raw.githubusercontent.com/rangehow/ToFu/main/install.sh \
  -o "$receipt_dir/install.sh"
bash "$receipt_dir/install.sh" --dir "$HOME/tofu" --non-interactive \
  --result-json "$receipt_dir/result.json"
```

Run the following from an existing Tofu checkout. This keeps its Git revision
and local edits (the checkout always builds from source). Use your command
runner’s background support if its foreground timeout is shorter than the
build.

```bash
receipt_dir="$(mktemp -d "${TMPDIR:-/tmp}/tofu-install.XXXXXXXX")"
bash install.sh --no-update --non-interactive --dir "$PWD" \
  --result-json "$receipt_dir/result.json"
```

For a new checkout, clone the repository into the requested empty directory and
then run the same command there. For an install-only request, pass `--no-launch`.
Supply a user-provided API key with `--api-key-file`.

Wait for the installer to exit. Read its exit status and the receipt. A
`ready` receipt contains the verified application URL. An `installed` receipt
means bundle/source and storage preparation completed and no application was
started. `source` reports `prebuilt` or `source`; `phase`, `log` and
`duration_seconds` locate a failure. On failure, read the recorded log and
report the failing phase. Use a fresh receipt filename for each run.
