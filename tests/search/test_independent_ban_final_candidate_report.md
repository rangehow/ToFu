# Independent audit of URL-ban final candidate `2e09b76e`

## Verdict and immutable revision

**PASS within the offline guarded-Requests / settings scope below, not a claim that no other bypass exists.** Audit target is exactly `2e09b76e9ba5f85adbe9ba1d8c453219b10ea023` (final matcher candidate), not intermediary `1625cf53c86508a9f8eeddcdb7e3e87c9ed822a6` and not the previous audit pin `9d7687896917306446133ab0c0bfd5d6a3703351`. This target includes `8be84e0e Preserve legacy wildcard root normalization`. At the latest check `main` was `82f734ed77118210ed40b2f04c913edd9092fec9`, and `git merge-base --is-ancestor 2e09b76e... main` returned 1. **Candidate is not proven landed or live**; no checkout was switched or merged.

**FAIL remains separately known for an unrelated Settings partial-save bug on the old pin.** Its original repro is retained as `tests/search/test_independent_ban_settings_partial_save.py`, now written as a desired-contract assertion with `xfail(strict=True)`, not as a test asserting defective behavior. `--runxfail` yields the expected red failure: `saved=None`, `effective_bans=[]`, `refuses=False` rather than the preserved ban. The candidate and old pin have *identical Git blobs* for both `routes/config.py` (`52803d07f4517429c4b24c986026b7f6749dae07`) and `lib/search/saved_domain_lists.py` (`5c4600a18d606972d6b057e6ea8f49beb49a281b`). The unrelated candidate behavior is therefore not claimed fixed; this particular candidate was not dynamically rerun through the Quart partial-save repro. Coordinator was notified earlier and again of the identical blobs. At candidate `routes/config.py:742–761`, a gateway-only `search` payload rebuilds the section without carrying an omitted `skip_domains` forward.

**UNKNOWN:** real deployed process/version, production configuration, cross-process API→execution-host hot reload, installed wheel, real Chromium/MV3/background worker enforcement, all network transports/search verticals, and full-suite status. The browser is deliberately not started. No online incident is claimed.

## Method and source integrity

`tests/search/test_independent_ban_final_candidate.py` extracts the actual candidate's `lib/`, `tofu_search` package, matcher tests and supporting files with `git archive` into a per-test scratch directory. A child process starts with an allowlisted environment, its own `HOME`/`TOFU_DATA_DIR`/`TMPDIR`, and installs `socket.socket` construction plus DNS/connection refusal **before importing Requests, lib, tofu_search or pytest**. Imports assert their `__file__` paths lie in the extracted candidate snapshot. The external network transport is a synthetic in-memory callback. Reader/browser/auth fallbacks are disabled, private-address blocking is disabled solely to avoid DNS, and the normal source-ban `_should_fetch` and the actual guarded Requests adapter remain in place.

One third-party startup socket probe was attempted and blocked at construction; it never opened a socket. **Zero** socket or DNS attempts occurred during the operations. No real banned domain, credentials, production configuration, real browser or outside network was used. The initial raw-versus-prepared expectation for the `/*/..` case was corrected: raw `/a/../leaf` matches the raw pattern and is conservatively refused, whereas sending the *separately supplied* Requests-prepared `/leaf` is allowed. That is not asserted as a bypass; it illustrates the independent raw admission check.

Generated mirror validation uses the final candidate's actual generator contract, not a suffix-only comparison: byte-for-byte equality of full generated file with three-line header **plus every byte** of the authority; SHA-256 `48aeb9d99856715f4c4a8189b0c64d1db66a0ef65334775033ed574cfcead322` matches the generated header (`scripts/gen_packaged_search_runtime.py:19–32` in the candidate).

Author test files are also extracted from the same candidate and run in a separate child with socket/DNS interdiction: `packages/tofu-search/tests/test_url_blocklist_trailing_slash.py` and `tests/search/test_operator_ban_trailing_slash.py`: **60 passed, 2 warnings**. This is supplementary, not a substitute for the independent cases.

## Independent product-entry results

Command:

```sh
make test TESTS="tests/search/test_independent_ban_final_candidate.py tests/search/test_independent_ban_settings_partial_save.py"
# Show the expected old-pin Settings red test explicitly:
.venv/bin/python3 -m pytest -q --runxfail -p no:cacheprovider \
  tests/search/test_independent_ban_settings_partial_save.py
```

The combined command runs to pytest result **1 passed, 1 xfailed**; the project verification wrapper reports **incomplete**, exit 2, because it does not treat xfail as a completed verification. This is expected for the retained known defect, not a candidate pass. The separate `make test TESTS="tests/search/test_independent_ban_final_candidate.py"` candidate gate passed, 1 file executed, 0 reused, 0 incomplete (`tree 95c672cfc6c2`). The `--runxfail` command returns exit 1 on the old pin with the exact expected saved/effective/refusal mismatch; it is an intentional red result.

The matrix exercises the **candidate's actual** `search_settings.apply_updates`, real disk persistence, actual `lib.reload_config`, `read_effective`, candidate fetch pipeline and `_SSRFGuardAdapter`; no matcher or reload function is monkeypatched. For each case it explicitly builds the per-call `SearchConfig` from `lib.SKIP_DOMAINS` and inserts the in-memory transport. **This proves same-process persisted settings→lib reload→explicit call-bound config; it does not prove the host `search_bridge` auto-sync or any cross-process propagation.**

- 59 independently selected direct cases: original 26 + prior 15 slash-scope controls + 18 new controls. Each has before, saved-rule raw after and separately supplied Requests-prepared after = 177 fetch-entry decisions.
- Nine redirect scenarios: original 3 + 6 new encoded, double-encoded, IDNA, wildcard/dot and legal-sibling redirects = 9 fetch-entry decisions.
- Two real bidirectional unblock/persist/reload scenarios = 2 further fetch-entry decisions.
- **188 actual fetch-entry decisions**, **115 admitted in-memory transport sends**, zero forbidden network/DNS/socket attempts during operations. For each blocked direct/prepared target, the synthetic transport saw zero requests; for each blocked redirect it saw only the permitted first hop. Two allowed redirects each reached their second synthetic target.
- 14 old-ban positives, legal negatives and 3 malformed/indeterminate cases were checked; IDNA Unicode↔punycode, default :80/:443 and mismatch, IPv6, percent and double percent encoding, dot/backslash variants, host label boundaries, path glob, query/fragment, raw/Requests-prepared representations and redirects are included. Their remote server interpretation was not tested; refusal for an encoded ambiguity is a conservative policy decision.

Decisive request counts, same saved rule `final.example.test/restricted/`:

| input | before the rule | after persisted+real reload | actual decision |
|---|---:|---:|---|
| `/restrictedness/data.json` | 1 synthetic send | 1 synthetic send | allowed |
| `/restricted/data.json` | 1 synthetic send | **0 sends** | `skip_domain` |

Other decisive observations: `edge.example.test/*/..` still refuses `/` before transport, but admits `/else` both directly and as a redirect; `/*/%2e%2e` and `/*/%252e%252e` retain these tested root/sibling decisions. Saved `unblock.example.test/restricted` and `/restricted/` coexist; removing either leaves only the requested *other* scope, whose actual sibling fetch is respectively allowed or refused.

## Independent legacy compatibility comparison

Besides the entry-point matrix, a **supplemental** old-vs-candidate matcher comparison generated 24 no-trailing-separator rules × 30 paths × 4 origin forms = **2,880 distinct input combinations**; observed **0 differing decisions**. Rule forms include `*`, `**`, nested wildcard/dot, percent-encoded and double-percent-encoded dots, literal encoded `*`, and plain prefixes; paths include siblings, normalized and unnormalized dot segments, encoded separators, duplicate slashes, invalid UTF-8, and query/fragment; origin forms include HTTP/HTTPS, a true subdomain and a suffix attack. This independently checks a different cross product from the author's claimed 2,088; it does not repeat or certify that exact author data set and is not an end-to-end claim. The full list and generation loops are in the executable audit file.

## Candidate responsibility and known boundaries

- `lib/search/url_blocklist.py:148–179` preserves entry trailing separators; `:190–203` compares unblock scope; `:213–238` handles wildcard segment matching and explicitly avoids treating a normalized root-only wildcard variant as proof of an operator's trailing separator; `:241–271` evaluates scope.
- `lib/search/search_settings.py:102–113,135–163` validates, atomically persists, reloads and reports the effective list. `lib/__init__.py:260–304` reloads process-local state and fail-soft syncs a resident search bridge. `lib/search/search_bridge.py:959–963,1017–1022,1062–1068` copies current process policy into package config.
- `packages/tofu-search/tofu_search/fetch/core.py:240–245,509–510,647–649,847–862` checks raw/final inputs and treats a blocked hop as terminal; `fetch/utils.py:106–125` checks each Requests-prepared send before the host transport. Search result rows and one-hop deepen have their own source-ban filtering.
- `lib/browser/queue/_operator_ban.py:14–22,33–65` and `_dispatch.py:68–74,204–211` refuse non-passive extension commands on nonempty bans before enqueue and before delivery. This intentionally affects an otherwise allowed URL too. Candidate built-in Playwright `_check_render_policy` (`packages/tofu-search/tofu_search/fetch/playwright_pool.py:172–208,325–338`) checks both captured and current process-wide ban sets and fails closed if policy cannot be read. A new ban after browser network activity starts or a write in another process is not proven enforced; no actual Chrome was launched here.

## Reproducibility and checkpoint scope

- `tests/search/test_independent_ban_final_candidate.py`: exact candidate snapshot, isolated-child network guard, 188 real fetch-entry decisions, 2,880 supplemental comparisons, generated mirror byte check and two candidate author suites.
- `tests/search/test_independent_ban_settings_partial_save.py`: independent strict-xfail red test for the separately reported partial Settings save bug at the old pin; `--runxfail` makes the desired-contract failure explicit.
- Old-pin and intermediary reports/tests remain in earlier files/checkpoints. No production code was edited. The checkpoint is the evidence handoff, not a change approval, landing, full-suite qualification or proof of deployment.
- Two supplementary delegated reviewers did not produce usable results: one failed with a project-dispatch birth-association authorization error and the other was superseded. No partial agent output was used; the source reads and all numerical results above were performed locally by the auditing assistant. The delegation failure itself was not diagnosed as a platform defect.
