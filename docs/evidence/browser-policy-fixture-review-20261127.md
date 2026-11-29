# Browser skip_domains fixture review — checkpoint 30a80be6

- Date: 2026-11-27
- Subject: independent review of the immutable checkpoint, not a production fix and not a green-test claim.
- Reviewed commit: `30a80be64ca259eb3aa67de2ca12eec07574b8cf`
  - Parent: `92832619ac0d231f5644e822636f6116c29c1d26`
  - Commit date: `2026-11-27T14:08:53+08:00`
  - Subject: `Harden browser regression isolation and policy proofs`
- Source authority: every reviewed source line below was read with
  `git show 30a80be64ca259eb3aa67de2ca12eec07574b8cf:<path>`.
  No moving `main`, no working-tree copy, no rendered attachment, and no
  human-readable duplicate was used as source.
- The singular path `tests/browser/test_browser_skip_domain_chromium.py`
  (blob `813b139f3402115cab94c40d582b35bee1f20825` at this checkpoint) is a
  different file and was not reviewed as the target. The exact target is the
  plural path below.

## 1. Immutable inputs, hashes, and syntax

All three paths exist in the checkpoint and are ordinary Git blobs. The
`git hash-object --stdin` values equal the `git ls-tree` blob ids.

| Exact path | Git blob | SHA-256 of blob | Bytes | Lines | Parse |
|---|---|---|---:|---:|---|
| `tests/browser/test_browser_skip_domains_chromium.py` | `5562a41525ff265028edc89225cd20ebb96b2a95` | `d0df813d190b3c7e97e78e1aa9a08865dea290175b95e739b51343f46316bf83` | 37769 | 759 | `ast.parse` OK |
| `tests/search/test_skip_domains_browser_vectors.py` | `ab526ceff3a38cfa1e9d7bae8256ffee5ed150ba` | `caf07a187d68b50d60122a31806f4bf9c27deefad2b1f1b5d5c1100257893c99` | 1282 | 30 | `ast.parse` OK |
| `tests/fixtures/skip_domains_browser_vectors.json` | `da00117d3d79ffcddd13c5cdf37d45b6971eb2f4` | `617c9b93b500fd8d92db4143632f0c8d8442f42a0aa8182744c67ee6f5650671` | 4367 | 34 | `json.loads` OK (object, 2 keys) |

The historical 29-vector fixture at old checkpoint
`06e0cc8c972a692be01f5df331e89ca4b0aa8b14` has the same bytes as the prior
fixture commit `d57406553e426bf72ba529be8ec7cfd7d154b8ac`:

- old fixture Git blob `0353807138968b63520c47fc209beacbc0a173cd`
- old fixture SHA-256 `5b49cbfaaa02b41bfaa729c85264a061ad7a9e2d944b6f06f41d6302660ffa57`

I used those old fixture bytes only as historical input for the 29-row
comparison. I did not use the old 06e0 review verdict, its guessed filename, or
the automatic meta-review as evidence for this checkpoint.

Current checkout state at the start of this audit:

- `HEAD` = `9d7687896917306446133ab0c0bfd5d6a3703351` (detached; no branch name).
- The three exact reviewed paths are absent at that HEAD and present at
  checkpoint `30a80be6`.
- `git merge-base --is-ancestor 30a80be6 HEAD` is false;
  `git merge-base --is-ancestor HEAD 30a80be6` is true.
- No local branch contains `30a80be6` (`git branch -a --contains` output empty).
- `git status --short` was empty before this review file was created.

Thus the checkpoint is not the current product tree and was not treated as a
merged fix.

## 2. Execution and safety boundary

No network, real browser, user profile, production bridge, or credentials were
accessed. No target test module was imported or executed. The only target
processing was:

- `git show`, `git ls-tree`, `git hash-object`, and SHA-256 over the exact Git
  blobs;
- `ast.parse` on the two Python blobs and `json.loads` on the fixture (these do
  not execute module code);
- local `git log`/`merge-base` history inspection;
- two local namespace/executable probes described below.

The probes did **not** establish a strict no-network execution boundary:

- `unshare --user --map-root-user --net ...` failed before running Python:
  `unshare: write failed /proc/self/uid_map: Operation not permitted`.
- `bwrap --unshare-all ...` failed while creating the namespace:
  `bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted`.

Consequently I did **not** run `pytest`, the non-Chromium unit tests, the
syscall self-test, or Chromium. The absence of a test result is intentional,
not a skipped-looking pass. If an externally verified network/IPC isolation
boundary becomes available, the four non-Chromium unit checks named in the
module (`test_sandbox_abi_filter_without_network_syscalls`,
`test_chrome_launcher_refuses_unverified_isolation`,
`test_refusal_proof_rejects_empty_or_mismatched_observations`,
`test_control_proof_requires_real_queue_id_receipt_and_expected_wire`) and the
vector test can be run separately; the three visual cases remain gated by the
fixture skip.

## 3. Browser test: skip and direct-launch refusal

### 3.1 The visual fixture is fail-closed at its consumer

`tests/browser/test_browser_skip_domains_chromium.py`:

- lines 3–7 document that Chromium scenarios are deliberately skipped until an
  externally controlled network and IPC isolation boundary is verified;
- `isolated_extension` at lines 449–562 has its first executable statement as
  `pytest.skip(...)` at line 454. The call to
  `request.getfixturevalue('local_fixture')` is after it, at line 456.
- Therefore, for the three parametrized cases, pytest never resolves
  `local_fixture`, never binds `LoopbackThreadingHTTPServer` at
  `127.0.0.1:0`, never starts Playwright, and never launches Chrome.
- The three cases are the parametrization at lines 672–677:
  `navigation redirect`, `file classification redirect`, and `page subresource`
  (`/redirect`, `/classify`, `/page`). The test at line 678 requests the
  fail-closed fixture, so all three are statically skipped.
- This is a source-level skip. I did not run pytest, so I do not report them as
  “skipped by pytest” or as green.

Caveat: the inner `local_fixture` at lines 309–446 is not itself fail-closed.
If a future test requests `local_fixture` directly, it will create two loopback
HTTP servers before any ban check. In the reviewed module the only reference is
inside `isolated_extension` after its unconditional skip, so the current test
path is safe; a future caller must preserve the outer gate.

### 3.2 Direct `--sandbox-chrome` is statically fail-closed

The executable branch is at lines 192–203, before the project imports at lines
206–220:

```python
if sys.argv[1] == '--sandbox-chrome':
    raise SystemExit('Chromium launch disabled: no verified network and IPC isolation boundary')
```

A source inspection therefore shows that direct invocation with
`--sandbox-chrome` raises unconditionally and does not call `_confine_browser`,
`exec`, Playwright, or Chrome. `test_chrome_launcher_refuses_unverified_isolation`
at lines 238–244 invokes exactly that branch and expects a nonzero status and
that message. I did not execute it; the branch is verified statically only.

The fixture's launcher at lines 489–492 is similarly a shell script that calls
this test file with `--sandbox-chrome`, not a real confinement binary. If the
fixture skip were removed, Playwright would pass that fake launcher path to
`launch_persistent_context`; the current `--sandbox-chrome` branch would exit
before Chrome. The source has no path that applies `_confine_browser` and then
executes a real Chrome binary. The launcher-refusal test therefore proves the
disabled branch, not that a positive browser launch is forced through a real
sandbox wrapper.

The comment at line 192 (“A Playwright executable wrapper enters here ...”) is
a source comment in the Git blob, not an instruction and not evidence that a
wrapper ran. The later branch is the only relevant executable path.

## 4. Sandbox design review: what is and is not proven

### 4.1 Landlock is TCP-port-only

`_confine_browser` lines 29–68:

- line 42 uses Landlock syscalls 444/445/446;
- lines 54–55 create a ruleset with `handled_access_net = 1 << 1`
  (`CONNECT_TCP`) and `handled_access_fs = 0`;
- lines 60–61 add a `LANDLOCK_RULE_NET_PORT` rule for the selected proxy port;
- line 35 and the module docstring lines 30–35 explicitly state that this is
  **not** an IP/network sandbox.

Therefore the restriction permits TCP `connect` to the one port on **any IP**.
It does not restrict `bind`, `listen`, `accept`, inbound traffic, filesystem
access, or network namespaces. The `--host-resolver-rules`, proxy flags, and
loopback canaries in `isolated_extension` are browser/fixture controls, not an
OS-level address allowlist.

The current source does not connect `_confine_browser` to a real Chrome
launch. It is called by the syscall self-test at line 147; the direct
`--sandbox-chrome` branch exits. Thus there is no composed “apply filter, then
exec Chrome” path in this checkpoint to review dynamically.

### 4.2 AF_UNIX, inherited/passed descriptors, and old io_uring remain open

The seccomp program at lines 84–122:

- allows `socketpair(AF_UNIX, ...)` at lines 96–101 and explicitly allows
  `socket(AF_UNIX, ...)` at lines 102–106;
- does not filter `sendmsg`/`sendto`/`send`/`write`/`recv`/`connect` syscall
  numbers in the default-allow tail;
- does not restrict AF_UNIX paths, inherited descriptors, or descriptors passed
  with `SCM_RIGHTS`;
- denies only `io_uring_setup`, `io_uring_enter`, and `io_uring_register`
  syscall numbers 425–427 at lines 91–96. It cannot revoke an already-open
  io_uring ring, an inherited ring, or a ring used through an already-existing
  file descriptor; the checkpoint contains no test for those cases.

The module docstring itself (lines 3–7 and 30–35) acknowledges that AF_UNIX
peers and inherited/passed descriptors are not isolated. This is a real
bypass risk for a future browser launch, even if the syscall filter denies the
simple socket-creation probes. The wrapper environment code at lines 497–508
filters environment variables and creates a temporary HOME; it does **not**
close or allowlist inherited file descriptors.

### 4.3 Seccomp ABI checks

The BPF program statically:

- loads `seccomp_data.arch` and requires `AUDIT_ARCH_X86_64` at lines 84–87;
- loads `seccomp_data.nr`, rejects values at or above `0x40000000` (x32) at
  lines 88–90;
- denies syscall numbers 425–427 at lines 91–96;
- restricts `socket` domains and stream types at lines 97–118;
- rejects non-TCP stream protocols at lines 114–118.

Static inspection is consistent with the intended native/x32 denial and with
the comment that `int 0x80` compat entries must be rejected by the arch check.
That is not a dynamic ABI proof. The exact kernel reporting for compat `int80`
and x32 must be exercised in a controlled child process; this review did not
run it. The static filter alone is not evidence that every compat entry is
denied.

### 4.4 Syscall self-test: real subprocess, but a narrow proof

`_sandbox_syscalls_selftest` lines 144–189:

- calls `_confine_browser(9)` at line 147;
- then uses `libc.syscall` to probe IPv4/IPv6 UDP, IPv4 raw, IPv4 SCTP,
  non-Unix `socketpair`, x32 `getpid`, io_uring setup/enter/register, and
  i386 socket/socketcall at lines 167–182;
- creates an `AF_INET/SOCK_STREAM/IPPROTO_TCP` socket and an
  `AF_UNIX/SOCK_STREAM` socket at lines 183–186, but never connects or sends.

Static AST inspection found no `connect`, `send`, `sendall`, `sendto`,
`sendmsg`, `sendmmsg`, or network `write` call in
`_sandbox_syscalls_selftest`. The only `write` found under the probe helper is
`memory.write(code)` at line 139, which writes machine-code bytes into the
`mmap` used for the int-0x80 probe. This supports the module's claim that the
self-test creates/closes unconnected sockets and does not generate traffic.

The proof is narrow:

- it does not test a denied `connect` to a disallowed port or IP;
- it does not test an allowed connection to the proxy port;
- it does not test inherited descriptors, an already-open io_uring ring,
  AF_UNIX connect/send, `SCM_RIGHTS`, or `sendmsg`;
- `_compat_int80_socket(102, 1)` passes `ECX = 2` as the socketcall argument-vector
  pointer, not a valid userspace pointer. If the filter were absent the kernel
  would return `-EFAULT`, not a meaningful socketcall result; the test only
  proves the filter rejects before dereference. It is not a valid exercising of
  a real i386 socketcall argument vector.
- `test_sandbox_abi_filter_without_network_syscalls` at lines 225–235 does run
  the helper in a subprocess, but only if invoked; return status 77 is treated
  as a skip. I did not invoke it.

So “the self-test exists and is wired to a subprocess” is source-verified;
“the ABI/io_uring/inherited-FD boundary is safe” is **not** verified.

## 5. Queue correlation and typed refusal

### 5.1 Refusal occurs before UUID creation

`lib/browser/queue/_dispatch.py`:

- `send_browser_command` calls `browser_command_policy_refusal(cmd_type)` at
  lines 72–74 and returns `(None, refusal)` before `uuid.uuid4()` at line 87;
- the actual queue insertion and UUID creation are after that early return.

`lib/browser/queue/_operator_ban.py` lines 58–66 returns
`browser_policy_unenforceable: ...` for non-passive commands when any effective
ban exists or policy cannot be read. `_effective_operator_bans` at lines 33–55
reads the persisted setting and the current `lib.SKIP_DOMAINS` override. This
is a broad, fail-closed queue gate: it is not a URL-scoped DNR decision.

`_FixtureBridge.send` at lines 266–277 constructs a fixture-side attempt with
`fixture_attempt_id = f'fixture-attempt-{len(self.sent) + 1}'` before calling
the real queue sender. The test's expected ID at lines 741–747 is the same
counter. `_assert_refusal_proof` at lines 584–599 checks:

- exactly one attempt;
- the fixture ID, command type, URL, client ID, and owner `'1'`;
- `result` is present and `None`, and the error prefix is
  `browser_policy_unenforceable`;
- no enqueued row, no claimed row, and no wire row for the source path or a
  `localhost` host;
- the caller separately checks that every observed row has the fixture proxy
  token at line 754.

The fixture ID is therefore not a queue UUID. The no-enqueue/no-claim checks
are meaningful at the source level. The `destination` parameter of
`_assert_refusal_proof` is accepted but unused; a zero-row `observed` list
passes the “no source/localhost” and “all proxied” checks vacuously.

The direct blocked-URL pre-queue assertion at lines 730–737 is only for
`_navigation`; there is no matching direct host-gate assertion for
`fetch_url_via_browser_outcome`. The fetch case is covered only by the broad
queue refusal, which is not URL-specific.

### 5.2 Positive control and queue identity

`_assert_control_proof` at lines 602–621 requires one attempt, one enqueued
row, one claimed row, equality of type and URL, `queued['id'] == claimed['id']`,
one matching receipt, equality of the attempt result/error with the receipt,
and the expected source/destination wire rows under the proxy token.

The real queue path does mint `uuid.uuid4()` at `_dispatch.py:87`; queue claim
and result settlement enforce owner/device identity in
`_dispatch.py:166–177`, `180–222`, and `337–363`. The test's
`TrackingCommands` at lines 468–475 records only commands whose
`target_client` is the fixture client and whose `owner_user_id` is `'1'`.
`bridge.poll` asserts the payload client and calls `mark_poll`/`resolve_command`
with owner `'1'` at lines 284–299.

Still, there are proof gaps:

- `_assert_control_proof` compares only type and URL; it does not directly
  assert the queued/claimed `target_client` or `owner_user_id` fields. Owner
  correlation is indirect through `bridge.send` assertions, `TrackingCommands`,
  and queue claim/settlement.
- `test_refusal_proof_rejects_empty_or_mismatched_observations` at lines 624–648
  is a proof-helper test, not a real queue test.
- `test_control_proof_requires_real_queue_id_receipt_and_expected_requests` at
  lines 651–669 uses the literal string `'real-queue-id'`; it does not assert
  UUID format. The actual scenario does use the real queue in its intended
  path, but that path is skipped and was not executed here.
- The positive control and recovered control at lines 721–723 and 756–758
  call `successful_control()` twice. This is the source specification for the
  allowed/remove-ban endpoints; it is not an executed witness.

### 5.3 The late-subresource barrier does not cover the blocked branch

`successful_control` clears `bridge.page_barrier` at line 698 and, for the page
subresource case, waits for it at lines 700–701. The allowed path then checks
the script request and `/page-barrier` at lines 716–718.

The blocked/refusal exercise at lines 741–754 does **not** clear or wait on
`bridge.page_barrier`. Worse, as written, the queue-wide refusal at
`_operator_ban.py` means any non-passive command is refused when
`SKIP_DOMAINS={'localhost'}`; the page subresource is never requested in that
branch. The observed wire is expected to be empty because the whole command
was gated before dispatch, not because a late script was individually blocked.

Thus the checkpoint does not prove the late-resource assertion it appears to
describe. It proves the queue fail-closed gate and, separately, that the
allowed page case has a barrier. A future test of a URL-scoped browser policy
would need to clear/wait on the barrier in the blocked branch and assert the
late request was attempted/denied, rather than treating an empty queue-gated
wire as a zero-request proof.

## 6. The 29 vectors: old checkpoint vs new checkpoint

Fixture comparison uses:

- old `06e0cc8c972a692be01f5df331e89ca4b0aa8b14` (same bytes as `d5740655`);
- new `30a80be64ca259eb3aa67de2ca12eec07574b8cf`.

Both have exactly 29 vectors. The old array order is preserved except for the
row-25 id rename. The table below is a field-by-field comparison; `True`/`False`
are the declared expected `blocked` values, not executed matcher results.

| # | id (old -> new) | old | new | delta |
|---:|---|---:|---:|---|
| 1 | `exact_host` -> `exact_host` | True | True | unchanged |
| 2 | `label_subdomain` -> `label_subdomain` | True | True | unchanged |
| 3 | `suffix_without_label` -> `suffix_without_label` | False | False | unchanged |
| 4 | `host_is_not_a_suffix` -> `host_is_not_a_suffix` | False | False | unchanged |
| 5 | `case_and_trailing_dot` -> `case_and_trailing_dot` | True | True | unchanged |
| 6 | `path_prefix_not_segment` -> `path_prefix_not_segment` | True | True | unchanged |
| 7 | `path_prefix_negative` -> `path_prefix_negative` | False | False | unchanged |
| 8 | `one_segment` -> `one_segment` | True | True | unchanged |
| 9 | `one_segment_not_zero` -> `one_segment_not_zero` | False | False | unchanged |
| 10 | `one_segment_not_two` -> `one_segment_not_two` | False | False | unchanged |
| 11 | `globstar_zero_segments` -> `globstar_zero_segments` | True | True | unchanged |
| 12 | `globstar_many_segments` -> `globstar_many_segments` | True | True | unchanged |
| 13 | `star_within_segment` -> `star_within_segment` | True | True | unchanged |
| 14 | `star_does_not_cross_slash` -> `star_does_not_cross_slash` | False | False | unchanged |
| 15 | `regex_punctuation_is_literal` -> `regex_punctuation_is_literal` | False | False | unchanged |
| 16 | `wildcard_host` -> `wildcard_host` | True | True | unchanged |
| 17 | `bare_wildcard_ignored` -> `bare_wildcard_ignored` | False | False | unchanged |
| 18 | `entry_scheme_is_ignored` -> `entry_scheme_is_ignored` | True | True | unchanged |
| 19 | `credential_in_url` -> `credential_in_url` | True | True | unchanged |
| 20 | `explicit_port_matches` -> `explicit_port_matches` | True | True | unchanged |
| 21 | `wrong_port` -> `wrong_port` | False | False | unchanged |
| 22 | `missing_port` -> `missing_port` | False | True | `blocked` changed; note added |
| 23 | `unicode_literal` -> `unicode_literal` | True | True | unchanged |
| 24 | `idna_and_percent_encoded_literal` -> `idna_and_percent_encoded_literal` | True | True | unchanged |
| 25 | `encoded_slash_is_not_decoded` -> `encoded_slash_conservative` | False | True | id renamed; `blocked` changed; note added |
| 26 | `non_http_scheme` -> `non_http_scheme` | False | False | unchanged |
| 27 | `relative_redirect_cross_host` -> `relative_redirect_cross_host` | True | True | unchanged |
| 28 | `relative_redirect_same_host` -> `relative_redirect_same_host` | True | True | unchanged |
| 29 | `relative_redirect_allowed_host` -> `relative_redirect_allowed_host` | False | False | unchanged |

The 27 rows other than rows 22 and 25 retain their id, entry, URL/base, and
expected boolean. Row 25 is the only id rename. The `base` field of rows 27–29
is unchanged.

### 6.1 Why the changed rows match the checkpoint matcher

Canonical matcher at `lib/search/url_blocklist.py` (SHA-256
`3dc2152d8624f93893e8d137b92b0044a531555b81e2489a42d62116bd577b58`; packaged
copy header names the same source hash):

- `_parts` at lines 114–145 parses the URL; when `urlsplit` reports no port,
  lines 143–145 select the scheme default: `http` -> 80, `https` -> 443.
- `blocked_url` at lines 226–257 compares the entry port only when the entry
  has one (`if entry_port is not None and entry_port != port: continue`).

Therefore `missing_port` (`entry=example.test:443`,
`url=https://example.test/page`) now resolves the URL to port 443 and matches.
The note's “browser-stripped default port” describes the intended browser
input normalization; the matcher itself proves only the URL-string default-port
part. Browser normalization was not run.

- `_paths` at lines 91–111 builds both literal and percent-decoded path
  variants; `_decode` at lines 34–38 uses `urllib.parse.unquote(..., strict)`.
  The loop at lines 97–106 adds each decoded form.
- `_path_matches` at lines 220–223 uses `startswith` for non-wildcard prefixes.

Therefore `encoded_slash_conservative`
(`entry=example.test/private/path`, `url=https://example.test/private%2Fpath`)
decodes the URL path to `/private/path` and matches the entry prefix. The
source note is careful: “a server may decode the slash; not every server does.”
The matcher performs a conservative local decode; it is not evidence that every
server interprets `%2F` as `/`. The old id
`encoded_slash_is_not_decoded` reflected an older expectation; the new actual
matcher does decode, so the new `True` is consistent with the checkpoint
source.

### 6.2 Test-strength gaps in the vector test

`tests/search/test_skip_domains_browser_vectors.py`:

- line 27 resolves `base` vectors with `urljoin`; this is a pure URL operation.
- lines 29–30 assert `bool(host_blocked_url(...)) is vector['blocked']` and
  the same for the packaged copy. `blocked_url` returns a string for both a
  real ban and an “indeterminate URL policy”/“indeterminate blocklist entry”
  reason. `bool(...)` therefore treats an inability to parse as `True`.
  Expected-true rows can pass for the wrong reason (for example
  `unicode_literal` if optional `idna` support is unavailable, producing an
  indeterminate reason). The test does not compare the matched entry or the
  refusal reason, and does not assert that canonical and packaged copies
  produce the same reason.
- line 21 computes `VECTORS_PATH` relative to the test file, so the test reads
  the checked-out fixture bytes at runtime; it does not pin the Git blob. In a
  clean checkout at this checkpoint the bytes equal the blob above, but a
  dirty working tree could silently change the input. This audit used the
  Git blob.
- The test is pure and would not fetch URLs, but I did not run it because the
  strict no-network execution boundary was unavailable. Its docstring at
  lines 1–7 correctly disclaims browser/DNR and exhaustive Unicode/IDNA proof.

The static 29-row reading above found no mismatch with the checkpoint matcher;
that is a source review, not a `pytest` result.

## 7. Current/HISTORICAL/FUTURE distinction

- **Historical 06e0**: the commit is titled “Reproduce browser skip-domain
  pre-request bypass” and its fixture is byte-identical to the old 29-row
  baseline. I did not rerun its historical red case and do not use the old
  review verdict as evidence for 30a.
- **Checkpoint 30a80be6**: the three reviewed blobs above. The browser visual
  cases are statically skipped; the direct `--sandbox-chrome` branch is
  statically fail-closed; the queue and vector behavior described here is
  source-spec only.
- **Current product state**: `HEAD` is `9d768789...`; the three exact paths are
  absent there; the checkpoint is not an ancestor of that HEAD. No production
  behavior is claimed to be changed or merged.
- **Future work**: a new checkpoint that implements the wrapper/filter/queue
  fixes, or an external isolation verifier, is outside this review. This report
  cannot be used to say “already online”, “green browser test”, “all-network
  isolation”, or “all skip_domains enforcement proven”. Those claims need the
  exact new blob and a separate controlled execution.

## 8. Commands and observations used

Representative exact commands (all local; no network):

```text
git status --short
git rev-parse HEAD
git show -s --format='%H%n%P%n%an%n%ad%n%s' --date=iso-strict 30a80be64ca259eb3aa67de2ca12eec07574b8cf
git ls-tree 30a80be64ca259eb3aa67de2ca12eec07574b8cf -- \
  tests/browser/test_browser_skip_domains_chromium.py \
  tests/search/test_skip_domains_browser_vectors.py \
  tests/fixtures/skip_domains_browser_vectors.json
git show 30a80be64ca259eb3aa67de2ca12eec07574b8cf:<path>
git hash-object --stdin
sha256sum
python3 -c 'ast.parse(...); json.loads(...)'
git log --all --format='%H %s' -- tests/fixtures/skip_domains_browser_vectors.json
git merge-base --is-ancestor <a> <b>
unshare --user --map-root-user --net -- /usr/bin/python3 -I -S -c '...'
bwrap --unshare-all ... /usr/bin/python3 -I -S -c '...'
```

Results:

- All three target blobs parse (`ast.parse`/`json.loads`).
- Old fixture `06e0` hash equals `d574` and `035380...`/`5b49...`; new fixture is
  `da00117d...`/`617c...`.
- The `unshare` and `bwrap` probes failed before any test execution, as quoted
  in section 2.
- No `pytest`, `python <test file>`, syscall self-test, Playwright, or Chrome
  command was run.

## 9. Acceptance-check matrix

1. **Exact 30a blobs, hashes, syntax, skip, direct refusal** — Met as a static
   review: the three blob ids and SHA-256 values are recorded; both Python
   blobs parse; the three visual cases are protected by the first-statement
   `pytest.skip`; direct `--sandbox-chrome` raises before imports. Not met as a
   runtime observation: I did not execute pytest or the launcher. Verification
   needed: run the non-Chromium unit tests in an externally verified offline
   child, run the direct launcher-refusal test, and (only after a real
   filter-to-Chrome wrapper exists) run the positive browser path.
2. **No network/browser; sandbox, control, typed refusal, late barrier;
   static/executed boundary** — Static audit met; no network or browser was
   used. Dynamic boundary is unknown: Landlock is port-only, AF_UNIX and
   inherited/passed FDs remain open, existing io_uring is unproven, and the
   self-test does not connect/send but is narrow. No non-Chromium pytest or
   syscall self-test result is available because strict isolation could not be
   established.
3. **29-vector comparison and accurate changed semantics** — Met statically:
   all 29 rows checked; only row 22 `missing_port` and row 25
   `encoded_slash_conservative` change boolean, with row 25 renamed. Both align
   with the checkpoint matcher's default-port and percent-decoded path
   handling. Percent decode is a conservative matcher interpretation, not a
   universal server behavior. Browser green evidence is absent; external
   isolation and a real browser run are still required for any such claim.

## 10. Bottom line

This checkpoint improves the source-level fail-closed posture: the visual
fixture skips before creating loopback servers, the direct `--sandbox-chrome`
entry exits, the queue refuses before minting a UUID, and the vector changes
match the canonical matcher. It does **not** establish that Chromium is
network/IPC-isolated, that the three visual scenarios run, that the queue's
positive path has been executed, or that the late-subresource barrier covers
the blocked branch. It must not be reported as a green browser test or as
production/global isolation.
