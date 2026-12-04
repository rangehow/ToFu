# Native workspace prototype

This Rust package hosts two cleanly separated surfaces:
1. `src/lib.rs`: standalone native immutable manifests, content-addressed file versions, branch/WIP state, declared-path capture, reconciliation, and checkout. It never invokes Git or imports application modules.
2. `src/service.rs`, `src/green_spine.rs`, `src/bin/tofu_git.rs`, and `src/bin/tofu_land.rs`: libgit2-backed Git exchange (`tofu-git`) and the durable Green Spine landing/verification authority (`tofu-land` — batch planning, CAS `refs/tofu/verified`, O(log N) first-parent bisect, in-memory merge, object-only `mainline=1` revert commit creation, and safe worktree orphan audit; zero external `git` subprocesses).

The native workspace contract is `contracts/native_workspace_v1.schema.json` (`docs/NATIVE_WORKSPACE.md`); the Green Spine contract lives in `docs/modules/project_integration.md`. Read the root repository guidance and `docs/MONOREPO.md` before changing package or distribution boundaries.

Declared tracked-path capture is distinct from complete reconciliation. Never infer complete working-tree state from declared paths or filesystem events. Opening loads durable state and does not replace a WIP recovery pointer; arbitrary external writers are outside snapshot isolation. Do not add Git-shaped compatibility state or silently turn this prototype into integration authority.

`src/landing_preview.rs` previews local edits against the Green Spine merge
tree for `tofu-land preview-landing`. It reads only candidate paths and keeps
uncommitted blobs in a private temporary object database.

Use fresh-file write/sync/rename/directory-sync publication for durable state. Validate paths at every public boundary, preserve symlink targets and executable modes, and refuse to overwrite uncommitted or unexpected content. No hardlinked editable working files.

Run `cargo test --manifest-path packages/tofu-workspace/Cargo.toml`. Keep tests synthetic, local, parallel-safe, and independent of Git and the application.
