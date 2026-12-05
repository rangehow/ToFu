# Locate the native CLI for the selected checkout. The Rust controller owns
# worker identity, approval, manager acquisition and the lifecycle result.
exec_native_lifecycle() {
  local project="$1" action="$2" manager="${TOFU_MANAGER_BINARY:-}" sibling='' candidate
  shift 2

  if [[ "$manager" == */* ]]; then
    sibling="${manager%/*}/tofu"
  fi

  for candidate in \
    "$sibling" \
    "$project/target/release/tofu" \
    "$project/target/debug/tofu" \
    "$project/packages/tofu-cli/target/release/tofu" \
    "$project/packages/tofu-cli/target/debug/tofu" \
    "$(type -P tofu || true)"
  do
    if [[ -f "$candidate" && -x "$candidate" ]]; then
      exec "$candidate" ctl "$action" --project "$project" --ensure --require-approval --check-inherited-env "$@"
    fi
  done
  echo "tofu CLI not found for $project. Build it with make build-native or add tofu to PATH." >&2
  exit 127
}
