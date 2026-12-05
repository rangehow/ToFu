#!/usr/bin/env bash
# Run the native release gates in the exact exported candidate directory.
set -euo pipefail
GATED_DIR="${1:?expected exported candidate directory}"

echo ">> exported-tree gates: Rust formatting and tests, HTTP contracts, frontend"
make -C "$GATED_DIR" -k lint test-full contracts-check test-frontend || {
    status=$?
    echo ">> exported-tree gates FAILED." >&2
    echo "   Fix the source or the export keep-list, then re-run." >&2
    exit "$status"
}
echo ">> exported-tree gates green"
