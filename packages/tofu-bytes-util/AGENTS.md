# `tofu-bytes-util` guidance

Leaf crate (zero `tofu-*` dependencies) owning exact-copy byte, UTF-8, and
pure-std helpers shared by first-party crates: `sha256_hex` / `sha256_reader` /
`sha256_file` digests for stable identifiers and cache keys, `truncate_chars` /
`truncate_chars_str` / `floor_char_boundary` Unicode scalar and UTF-8 boundary
truncation, `normalize_project_path` / `normalize_project_path_str` /
`posix_normpath`, `constant_time_eq`, `hex_val`, `decode_hex`,
`decode_hex_exact`, `strip_exe_suffix`, `now_unix_ms_u64` /
`now_unix_ms_i64`, `format_commas_*`, `python_float_repr`, `py_round`,
`py_str_repr`, `expand_icase_pattern`, `html_escape` / `html_escape_no_quote`,
`percent_encode_component` / `percent_decode_bytes` / `percent_decode_lossy`,
`is_truthy_env_value` / `env_truthy`, `is_executable_file`, `fs_safe` (`open_regular_nofollow*`,
`read_regular_nofollow_bounded*`, `create_unique_temp_file`,
`write_file_atomic*`), `http1` (RFC 9112 bounded header/body framing,
`read_http1_response_head`, streaming `Http1BodyReader`, `decode_chunked_bounded`),
`civil` (exact proleptic Gregorian calendar arithmetic, `utc_ymdhms` /
`format_utc_*` formatters, + RFC 9110 `Retry-After` / HTTP-date parsing), and the ZIP
record signatures plus little-endian readers used by the deterministic ZIP
writer (`tofu-research`) and the streaming ZIP64 reader (`tofu-knowledge-studio`).
`legacy_md5` provides `md5_digest` and `md5_hex` for existing wire protocols
and persisted path identifiers.

Rules: keep this crate dependency-free beyond workspace `sha2`/`hex` and
Unix-only `libc` (for zero-`unsafe` `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`
constants); helpers must stay byte-identical to the semantics they replaced
(digest vectors and reader bounds are pinned by unit tests). Domain logic
(JSON canonicalization, ZIP entry policies, CRC) stays in the owning crates.

Verification:

```sh
cargo test --locked --offline -p tofu-bytes-util
cargo clippy --locked --offline -p tofu-bytes-util --all-targets -- -D warnings
```
