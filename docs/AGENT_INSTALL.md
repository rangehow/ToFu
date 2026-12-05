# Install Tofu with a coding agent

Use this procedure when the user asks you to install Tofu from source on Linux
or macOS. Choose the user’s checkout or requested destination. Installations can
use a provider configured later in **Settings → Providers**.

Check for Git, Cargo, Rust, make, a C compiler, Node 22.12+/24+/26+, npm and
Chromium. The [source install guide](INSTALL.md) describes the requirements
and the `TOFU_CHROMIUM` setting for a browser outside PATH. Report a missing
tool before running the installation.

Run the following from an existing Tofu checkout. This keeps its Git revision
and local edits. Use your command runner’s background support if its foreground
timeout is shorter than the build.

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
means source and storage preparation completed and no application was started.
On failure, read the recorded log and report the failing phase. Use a fresh
receipt filename for each run.
