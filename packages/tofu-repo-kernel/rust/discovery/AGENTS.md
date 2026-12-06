# Native repository discovery

## Scope

`packages/tofu-repo-kernel/rust/discovery/` is the gix-based repository
discovery library (`tofu-repository-discovery`): project detection, common-dir
resolution, scoped path discovery and submodule/index observation.

## Boundaries

- Read-only repository inspection; it never writes refs, the index or worktree
  files.
- A linked worktree, bare repository, submodule or plain directory is reported
  by its actual identity; an unreadable repository is a typed refusal, not an
  empty file set.
- The caller owns caching and lifetime; discovery returns a snapshot.
- No Python or shell fallback for discovery.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-repo-kernel/rust/discovery/Cargo.toml
```

The extraction crate is `packages/tofu-repo-kernel/rust/extraction/`.
