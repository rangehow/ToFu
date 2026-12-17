# `tofu-bytes-util` guidance

Leaf crate (zero `tofu-*` dependencies) owning exact-copy byte and UTF-8
helpers shared by first-party crates: `sha256_hex` digests for stable
identifiers and cache keys, `truncate_chars` / `truncate_chars_str` Unicode
scalar truncation, `normalize_project_path` / `normalize_project_path_str`
trailing-separator stripping, `constant_time_eq`, `python_float_repr`, and the
ZIP record signatures plus little-endian readers used by the deterministic ZIP
writer (`tofu-research`) and the streaming ZIP64 reader (`tofu-knowledge-studio`).
`legacy_md5` provides `md5_digest` and `md5_hex` for existing wire protocols
and persisted path identifiers.

Rules: keep this crate dependency-free beyond workspace `sha2`/`hex`; helpers
must stay byte-identical to the semantics they replaced (digest vectors and
reader bounds are pinned by unit tests). Domain logic (JSON canonicalization,
ZIP entry policies, CRC) stays in the owning crates.

Verification:

```sh
cargo test --locked --offline -p tofu-bytes-util
cargo clippy --locked --offline -p tofu-bytes-util --all-targets -- -D warnings
```
