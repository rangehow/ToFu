# Tool execution and settlement policy

This guide owns side-effect and result-settlement policy referenced by the
[tools domain map](../modules/tools_execution.md).

Verified skill installation accepts the task's existing Auto write grant,
including unattended execution. Manual mode requires an attended decision.
`ToolSpec.auto_approval_tools` is the declaration of this exception; other
receipt-requiring tools retain human confirmation by default. Both approval
paths mint an exact, expiring, single-use gateway receipt before the handler
can install. Scope, origin verification, bounded attempts, and immediate
instruction disclosure are owned by [the skills contract](../modules/skills.md).

## Web-source blocklist: `search.skip_domains` (operator bans; hosts and URL prefixes)

**Problem.** The blocklist only matched a substring of ``netloc``. Two
consequences: ``x.com`` also refused ``dropbox.com``, and a source that must
be excluded only at one path on a shared host (a repository owner on GitHub,
a dataset owner on Hugging Face) could not be expressed at all — either the
whole host was blocked or nothing was. A fetch-only check also left the same
URL reachable through search-result listings, browser navigation and
``run_command`` transfers (``curl``, ``python -c urlopen``, ``git clone``),
which is how an evaluation arm retrieved hidden tests from a public
repository mirror while the answer hosts themselves were refused.

**Decision.** One matching rule, owned by `lib/search/url_blocklist.py` and exported
to the standalone package as `tofu_search/generated_url_blocklist.py` by
`scripts/gen_packaged_search_runtime.py`:

* ``example.com`` — host rule: exact host and subdomains, any port.
* ``example.com/private`` — URL-prefix rule: the path must start with this
  prefix (prefix semantics, not whole-segment equality), so it also matches
  ``/private-more``. A configured trailing separator is part of the prefix:
  ``example.com/private/`` matches ``/private/`` and ``/private/file`` but not
  ``/private``, ``/private-more`` or ``/privateness/file``. Root ``/`` covers
  the host's paths. Repeated slashes participate in the same raw and normalized
  path variants; matching an ambiguous decoded or normalized variant still
  refuses the request. A trailing slash on a glob similarly requires a path
  separator after its final matched segment. Unblocking one scope does not
  remove the otherwise identical rule with the other trailing-slash scope.
* ``example.com/*/name`` — ``*`` matches exactly one path segment, so one
  entry can cover the same repository or directory under every owner.
* ``example.com/**/name`` — ``**`` matches any number of segments (none
  included); ``*`` inside a segment (``*mirror*``) matches characters within
  that segment only. An entry with any ``*`` matches segment by segment and
  covers everything below its last segment.
* ``*/<path pattern>`` — a ``*`` host matches every host; a bare ``*`` is
  ignored rather than refusing every URL.
* Scheme optional; case-insensitive; query/fragment ignored; a port in the
  entry pins the **effective** port (therefore `:443` also matches an HTTPS URL
  with its default port omitted, and `:80` similarly for HTTP). A rule without
  a port covers all ports. Non-HTTP(S) URLs never match.
* Both the entry and request use the same policy representation: Unicode
  domains are compared with their UTS #46/IDNA ASCII form, IPv6 literals use
  bracketed entry syntax and compare by address, and case-insensitive paths
  are checked both as written and with percent decoding and dot-segment
  resolution. The path variants also account for backslash separators and
  servers that decode encoded separators; encoded stars in entries remain
  literal, not globs. This deliberately refuses an ambiguous encoded path if
  a server could interpret it as a banned path; it does not assert that all
  servers perform that decoding. Query and fragment do not become paths.
* The original URL and the actual prepared/browser request URL must each be
  checked. Resolve each relative redirect against its response URL before
  checking the resulting absolute URL. The Requests adapter checks before
  shared route admission; browser owners must either call the same Python
  policy at their own pre-request boundary or refuse the operation when they
  cannot enforce it, rather than implementing a second matcher. If an active
  ban cannot safely be compared (for example invalid UTF-8 in a
  path, an ambiguous numeric address, or unavailable IDNA processing), the
  policy returns an explicit indeterminate reason and refuses the request.
  Empty lists, blank entries and the bare `*` retain their existing meaning.
* Settings and `update_search_settings` write the same operator list without
  stripping `www`, ports, path case, or single-label hosts. Unblock removes
  only the same rule scope (case and ignored scheme do not distinguish it).
  The optimizer's separate fetch-quality list retains its own normalization.
  A Settings Save of the whole Search tab preserves every saved `search`
  member its body omits: updating only `gateway` (an older client, or a
  partial save) must not silently delete `skip_domains`, its schema or the
  optimizer-owned `fetch_skip_domains`. An omitted schema-1 list keeps its
  exact raw entries and missing schema, so its historical seeded fetch-quality
  defaults never become operator bans merely because an unrelated setting was
  saved; only an explicitly present list performs the documented schema-2
  migration. An explicitly present `skip_domains` must be a JSON list: `[]`
  is an authorized clear, and `null` or another type is rejected instead of
  being read as an empty list that silently drops every ban. List elements are
  checked by the same authoritative parser before any write: documented inert
  forms (blank text, a bare `*`, a non-HTTP scheme) remain admissible, while a
  non-string or an entry the matcher cannot compare safely (for example an
  unsupported host wildcard) returns a typed 400 and leaves the saved file and
  effective rules untouched. Other settings
  sections and unrelated saved fields are likewise untouched by a partial
  save, while retired search tuning keys remain dropped. This is an omission
  rule inside the one Settings writer, not a second policy or permission
  bypass: an authenticated Settings Save that sends an explicit clear still
  clears, per the existing route authorization.

Refusals match the original input, then project only the displayed rule and URL:
userinfo and fragments are removed, recognized credential values and the bound
owner's known values are redacted, and query arguments are withheld because a
shell token can end partway through a known credential. Normal host/path and the
operator-ban reason remain visible when safe. An unprovable task identity or
credential scope produces a generic refusal without input details; an
unreadable operator policy is a generic fail-closed block. Neither turns a
blocked URL into an allowed one. This applies to the shared pre-hook refusal
text, not to matching, navigation or the supplied tool arguments.

**Problem:** Requests and WHATWG prepare URLs differently from raw user input,
so Unicode, escaped paths, normalized dot segments, IPv6 spelling and omitted
default ports could evade a literal comparison. **Decision:** compare both
sides in this one policy before each actual request; when several server path
interpretations are possible, refuse if any matches. **Alternatives rejected:**
rejecting all IDNs or ports, relying only on the final response (already sent),
or duplicating browser-specific matching rules. **Trailing separator:**
stripping the operator's final slash widened a directory-only ban into a
sibling-prefix ban, and made distinct saved rules indistinguishable on unblock.
Keeping the separator in the single authority preserves explicit scope;
stripping it or adding a second matcher was rejected.

The glob forms exist because a benchmark copy is often nested deep inside an
unrelated repository or proxied through another host
(``github.com/<any>/<repo>/tree/main/tasks/.../terminal-bench-2-1/...``,
``r.jina.ai/https://github.com/...``): a prefix or one-segment rule cannot
name it, while ``*/**/*terminal-bench*`` refuses it everywhere. Alternative
rejected: turning every ``*`` entry into an unanchored substring search,
which would silently change what existing ``github.com/*/name`` entries mean.

**Bans versus fetch-quality skips (2026-11-08).** *Problem:* the same list
also carried fetch-quality skips — the nine JS/social hosts whose pages yield
no extractable text, seeded into every saved list as defaults, and the Daily
Optimizer's junk-domain blocks. Once the list became a ban on every surface,
those skips silently refused ordinary `run_command` and browser access to
YouTube, X, TikTok and similar hosts, with a refusal claiming the operator
chose it. *Decision:* the two intents are separate lists with separate
enforcement. `search.skip_domains` holds operator bans only (Settings UI,
`update_search_settings`, evaluation configs) and is empty by default.
Fetch-quality skips are tofu-search's built-in `fetch.utils.NO_TEXT_DOMAINS`
plus `search.fetch_skip_domains`, written only by the optimizer's
`block_search_domain` action: the fetch gate refuses them (`reason:
fetch_skip`, after the reader tier and connected auth sources) and one-hop
deepening skips them, but search listings, the browser tools and
`run_command` still reach them. A `skip_domains` list saved before the split
(no `skip_domains_schema`) is read without the nine seeded hosts; the next
write stores schema 2 (`lib/search/saved_domain_lists.py`), so entries added
afterwards are honoured as written. *Alternatives rejected:* dropping the nine
hosts on every read would make a deliberate operator ban of them impossible;
keeping the optimizer on the ban list would reproduce the same refusal for
every domain it auto-blocks; telling a transfer from a mere mention in shell
text cannot be done reliably, so the hook refuses matching literal lowercase
HTTP(S) URL tokens and is limited to the operator-ban list.

The native public page reader snapshots the saved fetch-quality rules once per
`web_fetch` call, including batches, and checks every target before making its
HTTP request. A refusal on a redirect reports that the read encountered the
rule after the first HTTP request. The rule is scoped to this reader. Explicit downloads, configured
provider APIs, and approved named HTTP services use their own existing
admission.

For server-side anonymous fetches, every HTTP redirect target is checked by the
same request adapter *before* shared route admission and network delivery.
A banned hop terminates the page read with `skip_domain`; the host must not
replay that refusal through binary staging or browser fallback. Byte downloads
apply the same rule to both their initial URL and every redirect. A final-URL
check also prevents a custom transport seam from publishing banned content,
but cannot undo a request already made by such a seam. This adds no route,
retry, proxy or configuration policy. **Problem:** checking only the requested
URL allowed an apparently permitted redirector to deliver a banned source.
**Alternative rejected:** checking only the final response prevents publication
but still contacts the forbidden target. Loopback and host tests:
`packages/tofu-search/tests/test_fetch_redirect_bans.py` and
`tests/tasks_pkg/test_fetch_redirect_policy.py`. Reader and search-vertical
API requests through `tofu_search.http_client` apply the same matcher before
creating the request and on every redirect hop; the browser scrape provider
checks its requested URL before opening a tab and the final tab URL before
extraction (`packages/tofu-search/tests/test_http_client_ban.py`,
`tests/browser/test_browser_scrape_provider.py`).

### Browser bridge containment for operator bans

The current MV3 extension cannot guarantee
per-command pre-request enforcement for redirects and subresources: in
particular, browser and page service-worker requests can have no tab identity.
The authenticated browser-queue owner reads the saved operator list (using
`saved_skip_domains`, including its schema migration) before enqueue and again
before delivering a command. With any nonempty operator-ban list, or if the
settings cannot be read, it refuses browser commands that can initiate a
request or run page code with `browser_policy_unenforceable`; it does not
pretend that a final-URL check stopped the request. This is deliberately
coarse: even an otherwise allowed browser URL is unavailable while the list is
nonempty. Explicit read-only and cleanup commands remain available; the
separate fetch-quality list does not trigger this refusal. Removing the ban
restores the existing extension path without granting a new permission. Direct
server HTTP continues to use its own per-hop canonical matcher. Callers cannot
supply a weaker browser policy in command arguments.

This containment does **not** cancel a command already delivered to an old
extension when settings change, and it does not control unrelated user tabs or
existing background workers. A complete selective browser policy needs a
verified per-command request identity and lifecycle, including service workers,
rule changes, disconnects and browser restart. Neither a post-response check
nor a tab-only DNR rule provides that guarantee. Until that work is complete,
the bridge does not advertise a pre-request enforcement capability.

**Pooled fetch renderers with operator bans.** The pool's anonymous fetch and
cookie-replay fetch/search cannot prove that a page route intercepts all
Chromium requests, including service workers, WebSockets and background
activity. With a non-empty call-bound `skip_domains`, these built-in render
operations therefore raise `PlaywrightPolicyRefusal` with reason
`browser_policy_unenforceable` before starting or submitting a browser call;
they do not return an empty page or claim that the
initial URL itself matched a ban. Direct HTTP remains available under the
canonical per-hop matcher. With an empty ban, the existing renderer and its
call-owned context lifecycle are unchanged.

**Registered pool task kinds.** A host may register additional browser task
kinds on the shared pool. Every non-built-in kind is subject to the same
admission rule: an optional synchronous `policy_guard(payload)` runs before any
browser resource is acquired, and an unguarded kind refuses while the current
operator policy is nonempty. A guard returning false, or raising, is a
`PlaywrightPolicyRefusal` (`browser_policy_unenforceable`); no browser starts.
The host `page_preview` kind supplies its existing preview guard, so a pinned
passive local document remains the only allowed preview under a ban while
URL/active previews are refused. `pdf_render` remains the self-contained,
network-aborting built-in. In the Rust artifact route the browser owner prints
through a private DevTools pipe in disposable Linux network and PID namespaces.
Chromium keeps its own sandbox enabled and disables script execution before
receiving the document. Startup failure refuses printing, and cancellation or
the print deadline retires the browser tree and private profile. A guard is a
code-level host declaration, not a new user permission; the pool cannot prove
arbitrary handler code follows it.

`search.skip_domains` is deployment-wide, not per-owner. The host mirrors it
into the package-wide configuration when Settings reloads; the `SearchConfig`
snapshot a worker captured when its task was accepted does not see a later
write. Admission therefore checks the union of that captured list and the
package-wide configuration current in this process, both when the render is
submitted and again immediately before it creates a context or page. A ban
applied in the same process after acceptance but before browser use therefore
refuses with zero page requests; a new call after an unblock renders normally,
and repeated updates follow the latest value. An unreadable current policy
refuses rather than assuming no bans. A pending call whose captured snapshot
already held a ban keeps refusing after an unblock; only new calls see the
removal. This is deliberately conservative because a captured list may be the
caller's own explicit policy.

This check is process-local. A Settings save reloads only the process that
saved it, and the standalone package cannot read the host's persisted settings
store; a save made in another process may stay invisible to a task running
elsewhere until that process reloads. It also cannot revoke a render whose
network activity has already started: Stop/cancel joins its context cleanup,
but there is no trusted settings-change notification that cancels an in-flight
page. Complete cross-process and in-flight enforcement needs a host-supplied
current-policy port or a settings-change cancellation signal, not a second
matcher. **Problem:** an allowed page can redirect, embed a frame, issue XHR, or launch
a service worker which contacts
a banned target before a final URL/content check. **Alternative rejected:**
relying on `page.route` or final-content filtering without proof that all
browser traffic and state are covered. This rule concerns the pool's built-in
fetch/search operations, not arbitrary registered host handlers, whose own
browser owners must enforce their policy. Executable loopback Chromium and
cleanup specifications: `packages/tofu-search/tests/test_playwright_blocklist_boundary.py`
and `tests/search/test_playwright_pool_owner_policy.py`.

Enforcement and current limits by surface:

| Surface | Enforcement |
|---|---|
| `fetch_url`, search page fetches, one-hop deepening | `tofu_search.fetch.core` before the cache, reader and auth tiers, and `fetch.utils._should_fetch` (`reason: skip_domain`) |
| `web_search` listings (title/snippet/fetched excerpts) | `CandidateAccumulator.add_batch` refuses the row, so its URL and text never reach the model |
| Browser navigation, fetch, file export, and network-affecting commands | Pre-tool URL checks plus conservative refusal at the browser queue owner while operator bans exist; no selective per-hop browser enforcement yet |
| `run_command` (curl/wget/urlopen/git clone) | pre-tool hook in `lib/tasks_pkg/tool_hooks.py` scans literal lowercase absolute `http(s)` URL tokens in command text. This is **not** a per-request network sandbox: dynamic URLs, uppercase schemes, redirects and other forms can bypass the scan. |

A refusal for a matched URL names the entry and tells the model not to retry
that URL by another transport; it is not a request for user approval. A
`browser_policy_unenforceable` refusal instead reports that browser rendering
cannot safely enforce a nonempty ban, without claiming the original URL
matched; the direct HTTP path may still be used under the canonical matcher.
Matching is configuration, not a new tuning knob: no threshold, count or
sampling behaviour was added.

**Pre-tool safety hooks fail closed.** `register_pre_hook(..., fail_closed=True)`
marks a safety-enforcement hook. If its policy cannot be
read or evaluated, or it raises an ordinary exception, the common
`run_pre_hooks` owner returns a safe blocking result before the handler,
provider or browser/command queue; it does not log or expose the exception
body, which may contain a URL. A cancellation still propagates as cancellation.
The registered URL hook is marked this way, and its exception path returns the
same observable refusal. Ordinary extension hooks without the marker retain
the existing logged-continue contract, and an explicit allow, explicit block,
empty rule set and normal ban change keep their existing results. The marker is
part of hook registration policy, not a runtime setting or retry/tuning knob.

**Alternatives rejected.** Keeping host-only matching and adding a second
`skip_url_prefixes` setting would split one operator intent across two lists
and require every consumer to learn both; blocking whole hosts would break
legitimate cloning/downloads on shared hosts; a content filter on fetched
pages would leak the URL and snippet before filtering and cost a page read.

**Verification.** Package tests `packages/tofu-search/tests/test_url_blocklist.py`
(grammar, boundary and precedence, run against the generated copy) and
`test_url_blocklist_surfaces.py` and `test_reader_handlers.py` (bans versus
fetch-quality skips), `tests/tasks_pkg/test_url_blocklist_hook.py` (shell and
browser refusals), `tests/tasks_pkg/test_prehook_safety_fail_closed.py`
(fault injection into the live matcher and a registered fail-closed entry;
streaming, serial and command-queue effects; unreadable settings, cancellation,
no error-text leakage, owner isolation, ordinary optional-hook tolerance, and a
fail-open runner mutation that must make the new specification red),
`tests/search/test_saved_domain_lists.py` (schema-1 read,
import-time lists and the shell hook), `tests/search/test_search_settings.py`
(entry normalisation), `tests/optimizer/test_optimizer.py` (the optimizer
writes fetch-quality skips only), `tests/evaluations/test_tb_source_guard.py`
(the evaluation projection refuses exactly the URLs the other arms refuse),
`packages/tofu-search/tests/test_url_blocklist_canonical.py` (original,
Requests-prepared and WHATWG URL forms, ambiguous-path refusals, scoped
configurations and a controlled transport),
`packages/tofu-search/tests/test_url_blocklist_trailing_slash.py` and
`tests/search/test_operator_ban_trailing_slash.py` (explicit separator scope,
redirects, actual scratch settings persistence and socket-prohibited fetch),
`tests/search/test_operator_ban_roundtrip.py` (scratch Settings API and tool
round-trip), `tests/tasks_pkg/test_operator_ban_real_tool.py` (actual search
and fetch handlers, including relative redirects), and the
in-container canary in
`evaluations/terminal_bench/source_guard.py::guard_check_program`.

### Fetch cache provenance and owner isolation

**Problem.** A process-wide URL-only preview cache could return a document
whose redirect or rewritten source became banned after it was stored; it could
also let one owner reuse a credentialed reader or browser result from another
owner. The HTML-head cache has the same source-chain requirement. The host's
individual `fetch_url` source capture uses `max_chars=0` and bypasses the
preview cache; that does not establish what happened in any particular Turn.

**Decision.** `tofu_search.fetch.cache` owns admission for both caches without
changing their existing expiry or capacity. A reusable entry needs an
identity-only certificate minted within the current fetch capture from actual
adapter-observed HTTP sends and a complete, consistent redirect history. Its
proof names the original and rewritten URLs, every contributing request
(including a separately certified declared alternate), the fetch kind and an
identity over every current `SearchConfig` field (callable ports contribute
their object identity). It must be explicitly public and either complete, or
an HTML-head range whose 206 response has a coherent zero-based interval and
length matching the request and the actually received representation bytes.
For the final document and every contributing alternate, cache certification
requires natural body exhaustion and a coherent `Content-Length`. Requests'
`iter_content` yields content-decoded bytes, so an unencoded body is checked
against that count, while a supported gzip/deflate body must also have an
observed urllib3 wire-representation count matching the header and a finished
decoder. The adapter snapshot must also establish an unconsumed stream at byte
zero; a final count alone cannot prove that the extractor received the prefix.
Unknown decoders, starting offsets or compression state cannot certify completeness.
Close-delimited and chunked responses also miss: the present transport does
not expose proof of the final chunk-trailer terminator, even when a normal
chunked body was fully received. These are cache-only refusals; the existing
fetch result, errors, byte budgets and pre-send security guards do not change.
This conservative choice lowers cache hits for those public responses until a
transport-owned completeness proof exists. Credentialed
request headers, cookies, `Set-Cookie`, `Vary`, and private/no-store/no-cache
directives cannot enter the shared cache. Private browser, authenticated and
reader content is not admitted into this cross-owner shared cache. Any nonempty
query on the original, rewritten or redirect-source URL is also ineligible:
the query itself may be a revocable bearer capability, regardless of its
parameter names. Such URLs are still fetched normally; even ordinary public
pagination queries incur another fetch instead of a shared-cache hit. On lookup the current fingerprint must match and the
single existing blocklist matcher checks the current request and every proved
source URL; unknown or legacy entries miss. Canonical URL forms and prepared
send URLs remain part of this single matcher's admission contract, not a
second cache-local rule. A documented byte-range or other partial content is
not promoted to a complete cache entry. The existing PDF budget-specific key
may retain a partial extraction only with its `truncated` diagnostic, which
is replayed on every hit. A hit is not authority to make a network request:
ordinary misses still use the existing pre-send guard at every redirect hop.

The ordinary page and HTML-head consumers capture and certify guarded HTTP
requests. Reader and connected-auth admission runs before public-cache lookup;
identity-bearing reader, authenticated, Playwright and host-browser results
never populate the shared public cache. Each proof also binds the admitted
result text; unknown headers, credentialed requests, unsupported policy values,
legacy entries, and incomplete response chains miss. HTTP origin freshness
can only shorten the existing cache retention, never extend it. A lookup and
each new HTTP send apply the same canonical matcher to both the captured
call policy and the deployment policy currently visible in this process.
As with pooled browser policy above, a settings update in a different process
is not visible until this process reloads; in-flight sends cannot be undone.
Verification includes real guarded fake transports in
`packages/tofu-search/tests/test_fetch_cache_provenance.py`,
`packages/tofu-search/tests/test_fetch_cache_transport_integrity.py` and synthetic
owner/device/credential cases at the MCP and search entrypoints in
`tests/search/test_fetch_owner_scope*.py`.

Content-filter output is a different, non-HTTP cache boundary: its old key
hashed the input but did not establish the current principal, model authority,
or credential revision, and a rewrite result can itself contain private text.
The standalone package has no port to revalidate those facts, including an
opaque callable's mid-operation revocation, so filter-result reuse is disabled
rather than borrowing the HTTP proof or guessing identity. Existing retention
settings remain unchanged but do not currently make filter results cacheable.
Repeated identical filtering can therefore cause another LLM call; when no call
fits the remaining budget, the established fail-open path returns the source
rather than replaying an unverifiable old verdict. Restoring reuse requires a
host-owned current-authority/version port, not a new tuning knob.

**Alternatives rejected.** A final-URL-only check loses intermediate and
rewritten sources, and cannot prevent a banned request. A URL-only or ban-list
cache key cannot distinguish private owner/session content. Trusting old
unproven entries or silently filtering their results would claim evidence the
cache does not possess.

## Concurrent tool rounds (owner decision 2026-10-28)

**Problem:** every write-partition call — `run_command`, file writes,
non-read-only MCP tools, `kill` — ran one at a time on the dispatcher thread,
and `ask_human`/`await_task(wait)` plus blocking approvals ran inline in the
admission loop before any sibling started. A round of N slow commands cost the
sum of their durations, and one pending human answer or approval held back
every unrelated call of the round.

**Decision:** `execute_tool_pipeline` admits a round without blocking (parse,
authority and reusable-result checks), then `tool_dispatch/_execution.py`
starts every admitted call at once on the shared demand executor; its
idle-reuse hint never caps concurrency. Approval, the post-approval Stop check,
human-wait argument injection and pre-hooks run on the call's own worker, so a
pending human decision delays only that call; the reusable/prefetch hit is
checked there too, after those decisions, so a completed read never bypasses
the current occurrence's admission. One invocation-local lock keeps settlement
exactly-once while refusals settle from workers. Order survives
only where concurrent starts would silently change what sequential calls meant
and keeping it is cheap (`tool_dispatch/_ordering.py`):

- mutations of the same resolved file (`write_file`, `edit_file`,
  `apply_diff(s)`, compared after canonical rebinding and
  symlink resolution), `desktop_write_file` calls on the same device path,
  memory mutations of the same `memory_id`, and browser page actions on the
  same `tab_id` (an action without one conflicts with every tab) apply in call
  order; a successor waits for its predecessor's approval and handler before
  its own approval starts;
- `todo_write` revisions apply in call order, and so do repeated
  `integration_checkpoint` or `integration_submit` calls.

Tool messages still replay in provider call order. Each call keeps its former
lane's contract: writes, ordered state and ratified human waits have no pool
ceiling and no declared timer (an `execute` or legacy `execute_tools` batch carrier of such a call too: it
cannot return before that child, so a ceiling would only report a running
child effect as unknown; the workspace integration actions are ordered state
because their stall-supervised Git has no total deadline, 2026-11-10), run admission and handler in a copy of the
dispatcher's context (for example the swarm progress sink that `run_command`
output feeds), and after Stop are joined and keep their own receipt and effect
evidence. Every other call keeps the bounded contract: the pool ceiling and its
declared timer, measured from handler entry, and the Stop placeholder. A call
not yet in its handler when Stop arrives settles `aborted` without entering it.
A round that writes still never caches its write-sensitive reads, and
approval receipts mutate under the task receipt lock. Managed API controls
reach these same slots through the private, incarnation-bound transport in
`contracts/command_control_v1.json`; the authenticated owner, exact tool-call
identity and existing acknowledgement budget survive the process boundary.
Delivery never creates a new command or certifies handoff. Several foreground
commands can now run in one task on every execution path (see "Per-command
slots on every execution path" below): the task's single-command slots (the
`_subprocess_pid` mirror read by the interrupt route, abort signal and stall
reaper, and `_cmd_handoff_control` read by the background route) name the
newest live command and fall back to the next one when it exits or detaches;
a background request reaches the exact call it names, every command can hand
off on its own elapsed time or a steer, and an interrupt addressed to one live
command is never consumed or voided by its sibling's read loop. The streaming
pre-executor still starts only read-only calls while a response streams; side
effects start only once the response is final.

**Alternatives rejected:** keeping a serial write lane, a global write lock or
a per-tool-name lock (each reintroduces the serial lane); ordering every
mutation of a round (loses most of the gain for unrelated files); deciding
approvals on the dispatcher before starting siblings (a pending approval still
delays their settlement); serializing foreground
commands to keep the single-command slots (forfeits command overlap). Writes
without a declared target (`run_command`, MCP tools) are not target-ordered:
their targets are unknowable, and the owner asked for them to overlap.

### Read-only qualification and the serial rollback (Python peer)

The Python pipeline exposes the same conservative selector the native
scheduler already has (same field name and qualification rule; the defaults
differ because the application's Python root loop already selected all-call
dispatch). `parallel_tool_names` is read from the task config by
`execute_tool_pipeline` before admission:

- absent: the owner-decided all-call scheduler above; no change to existing
tasks;
- an explicit list: only those side-effect-free reads may overlap. Writes,
ordered-state tools, execution gateways and confirmation-gated calls are
barriers: each waits for every earlier call and holds every later call, so a
read never observes a write issued before it and a write never races a read
issued after it. Qualified reads may overlap each other;
- `[]`: the full serial rollback, one call at a time in provider order.

`tool_dispatch._pipeline._declared_parallel_names` validates the list before
any handler can take an effect (a write/ordered/gateway/confirmation name or a
duplicate is refused), and `_qualified_call_predecessors` adds only
earlier-pointing waits, so ordering stays acyclic and Stop still releases a
waiting call. This is an explicit safety/rollback selector, not a tuning knob:
it does not cap normal overlap and it does not change the default policy.
`tests/tools/test_parallel_dispatch_overlap.py` pins the serial rollback,
the read-only qualification, invalid-selector refusal, per-call failure
reporting and identical final state between the two modes.

Known limits: native-application rounds follow these rules through the
settled call order ("Native application rounds" below), where a sibling counts
as admitted once it is approved, because Rust decides a round's approvals
before any call starts. The interrupt route and the durable interrupt sweep
still name the newest live command, not a chosen one.

Measurement (`/tmp` harness through the real pipeline, executor replaced by a
0.5 s sleep, median of three rounds): 4 writes 2.005 s → 0.506 s, 8 writes
4.009 s → 0.514 s. `tests/tools/test_parallel_dispatch_overlap.py` pins overlap,
same-target order, waits, approvals, Stop, replay order, working directories
and the max-not-sum round time; `tests/tasks_pkg/test_run_command_background_handoff.py`
pins concurrent foreground commands.

### Per-command slots on every execution path

**Problem:** the per-command view lived only in the conversation handoff
proxy. Swarm, Goal and Flow workers, headless requests and timers
ran `run_command` on the task itself: the first command to finish erased the
live sibling's PID mirror, a sibling's read loop voided an interrupt addressed
to another live command, and the stall watchdog judged task-level silence and
interrupted the newest command. A stalled command beside a finished sibling
therefore failed the whole worker task, and a chatty newest command could be
interrupted in place of the silent one.

**Decision:** `lib/project_mod/foreground_command_slots.py` owns the per-task
foreground-command registry. Both `run_command` runners always run against a
`CommandTaskView` (the conversation `DetachableCommandTask` extends it with
handoff), so every path publishes each command's PID into the registry, keeps
the mirror on the newest live command, hides an interrupt addressed to a live
sibling and voids it only once that pid no longer runs. Each command keeps its
own output clock. The stall watchdog (`reap_stuck_running_tasks`, judging with
`lib/tasks_pkg/liveness.py`) interrupts the live command whose own output has
been silent longest past `TOFU_STUCK_TASK_MAX_SILENT_SECS`, while the dispatch
heartbeat is stale; a sibling's output no longer hides it, and siblings keep
running. Only an interrupt that a live command leaves unconsumed past its
grace, with both task clocks stale, fails the task. The same ladder applies to
Swarm, Goal and Flow workers: a worker's silent command is interrupted and the
worker continues; a wedged worker settles with its own typed stall. Stop still ends every command, and a stdin prompt
keeps only its own command in the foreground. A child invocation hands a
command still running after `AUTO_BACKGROUND_AFTER_S` off and reads its handle
with `poll`; it owns no conversation delivery, so a steer never moves it, and
each concurrent call can also choose `background=true`.
A Flow parent blocked on a child invocation advances its clocks only through
child events, so it publishes the wait (`explained_wait.child_invocation_wait`)
and the reaper treats its silence as explained while that child is live: the
child's silent command is interrupted, never the whole Flow turn. Once the
child is stopped or settled, the parent's own clocks decide again, counting
from the end of that wait (`liveness.silence_origin`).

**Alternatives rejected:** clearing the mirror only when it names the
command's own pid (a live sibling still disappears when the newest command
exits first); keeping the task-level silence gate for the interrupt (a chatty
sibling hides a stalled command until it exits, and the newest command is
interrupted instead); a second registry inside `run_command.py` beside the
proxy's (two owners of one mirror); wrapping only `run_with_steer_handoff`'s
unattended branch (misses the other direct runner callers).
Specs: section 7 of `tests/tasks_pkg/test_run_command_interrupt.py` (real
subprocesses on an unattended worker task: interrupt one, watchdog after a
sibling exits, watchdog beside a chatty sibling, Stop, background beside a
foreground command) and the stdin case in
`tests/tasks_pkg/test_run_command_background_handoff.py`; the interrupt,
watchdog and stdin specs fail on the previous code.

### Task counters written by concurrent calls

**Problem:** with every call of a round running at once, handler-owned
read-modify-write updates on the task lose increments: the three-attempt skill
install budget admitted a fourth install, two identical `search_tools` calls
both counted as the first, two searches dropped each other's disclosed
schemas, and MCP search telemetry under-counted. **Decision:** each owner
makes its update one step under a module-level leaf lock
(`handlers/skills.py`, `handlers/tool_gateway.py` `_note_search_query`,
`tools/disclosure_state.py`, `context_telemetry.record_mcp_search`), matching
the existing task-local locks for execution budgets, receipts and media bytes.
**Alternatives rejected:** serializing those tools in `_ordering` (loses their
overlap for a microsecond update); a per-task lock dictionary on the task (state
copied onto the task for no gain). Specs force every reader to read before any
writer and fail on the previous code.

### Sibling gateway calls run concurrently (owner decision 2026-11-04)

**Problem:** `handle_execute_tools` held one per-task gateway lock across
normalization, a whole program or child batch, and settlement. Sibling
`execute_program` / `execute_tools` calls of one response therefore ran one at
a time while the round showed every one of them as running, and a slow program
held back unrelated siblings for its full duration.

**Decision:** exactly-once is scoped to the receipt key, never the task: one
occurrence executes under `_receipt_claim(task, receipt_key)`, so only replayed
copies of that occurrence wait for it. The task-shared gateway state (receipt
table, child round numbers, program ledger IDs, authoring-failure latches and
the direct-sibling delegation FIFO) is published under `_gateway_lock`, which
is never held across normalization, execution or settlement. Child row
allocation also announces those rows, so the lock is taken before the task's
event-lane locks and never while holding one; that keeps one sibling's rows
and events adjacent in both streams. Program parent rows and their adoption
evidence use a per-task leaf lock in `orchestrator/_programmatic.py`. Call
order survives through `_ordering`: the top-level pipeline (and native
`prepare_response`, through `publish_prepared_response_siblings`) publishes
the response's gateway occurrences in provider order (`GatewaySiblingOrder`)
before any of them runs. A child that `_ordering` orders (the same-target
mutations and `todo_write` above) waits until every earlier-issued sibling
has settled: a program picks its next child from data, so a later sibling
cannot know whether an earlier one will still mutate its target. Waits point
only at earlier calls, so they cannot cycle, and Stop releases every waiter.

An occurrence is its published call ID and round row, so a nested call that
reuses a call ID never takes or settles a sibling's place. The worker
submitted for an occurrence adopts it and settles it when that worker
returns, raises or is cancelled unstarted. A collection deadline only stops
waiting for the receipt: the expired worker keeps its place, because its
program may still mutate, and a write is unbounded, so a program returns only
after its own mutations ended. An occurrence no worker adopted never runs and
is released by whoever learns that first: the dispatch invocation's exit
(refused, failed before submission, Stop), a native callback joined without
a worker, the native gateway's close, or the next response's publication. A
nested `execute_tools` / `execute_program` call keeps its parent's place, so
its ordered grandchildren follow the same earlier siblings. Native callbacks
run `execute_tool_pipeline` with `publish_direct_gateway_siblings=False`, so
a callback never replaces the published order. Native `prepare_response`
publishes only the gateway calls the native runtime will dispatch without a
host decision: parsed without refusal (the argument contract and caller
envelope native admission checks) under a `read` permission. A call under a
write or approval permission runs only after an approval and never when it is
denied, so it takes no place.

**Alternatives rejected:** keeping the task-wide lock (the serial lane this
removes); a per-tool-name lock (two programs writing one file lose their call
order, and the concurrent-rounds decision above already rejects it); ordering
children across siblings by target only (an earlier program's future targets
are unknown until it runs); ordering the gateway calls themselves at the top
level (restores the serial lane for every program).

Alternatives rejected for settlement: settling every published occurrence
when its dispatch invocation exits (releases an expired earlier program that
is still running, so a later write can overtake it); publishing every parsed
native gateway call (a call the runtime never dispatches holds a later
sibling until Stop); reporting the native dispatched set from Rust before
callbacks (exact, but a native stdio contract change; the publication rule
already mirrors every per-call refusal for read gateway calls).

Known limits: an ordered child of a later sibling waits for every earlier
sibling, including ones that never touch its target. Direct (non-gateway)
siblings of the response are not part of this order; their relation to
gateway children is unchanged. Unordered children (reads, `run_command`, MCP
tools) never wait. A gateway call under a write or approval permission is not
ordered against its siblings. Native publication relies on Python's parse and
argument contract matching native admission (their differential oracles); a
read gateway call native admission refused without that refusal in Python
would hold a later sibling's ordered child until Stop or the native deadline.
Siblings settle concurrently, so the program authoring-failure latch counts
failures in settlement order. Specs:
`tests/tasks_pkg/test_gateway_sibling_concurrency.py` runs real JavaScript
programs through the real handler and pipeline: sibling programs meet on a
barrier (a task-wide lock anywhere on the path breaks it), a duplicate receipt
key executes once while other keys overlap, an ordered child of a later
sibling waits for the earlier sibling whether it returned or failed, an
expired earlier program still running keeps its place, Stop releases that
wait, a child re-entering the gateway from its worker does not deadlock, a
nested gateway call keeps its parent's place, a reused call ID never takes a
sibling's place, native sibling program callbacks overlap and keep the order,
and a native sibling that awaits an approval or whose callback fails first
never holds back a later write.

## Native application rounds (owner decision 2026-10-28)

**Problem:** the native application path kept the serial lane the Python
dispatch removed. The Rust scheduler (`packages/tofu-runtime/src/tool_scheduler.rs`)
started only explicitly qualified reads on their own workers and ran every
write, `run_command` and `todo_write` one at a time on its dispatcher thread,
and `NativeGateway.execute` serialized the same callbacks again behind one
lock. Four 0.5 s writes took 2.02 s and eight took 4.05 s (peak overlap 1).

**Decision:** application composition (`run_native_task`) selects
`concurrent_tool_dispatch` in the stdio contract. Rust starts every admitted
call of a round on its own joined worker (`Scheduler::concurrent`); a call
waits only for the earlier calls the host names. The host names them on round
settlement: `NativeGateway.prepare_response` runs the `_ordering` authority of
`execute_tool_pipeline` (`tool_dispatch.api.plan_concurrent_round`) over the
settled declarations and binds the result to the settlement's
`NativeToolOrder`; the `round_ack` carries it as `tool_order` (model call ID
to earlier call IDs). The gateway lock is not used in this mode. Results still replay in provider call order. Rust validates the
order (earlier calls of the same response only; required on returned
evidence, refused otherwise) before any approval or effect. A declared
predecessor that never reached dispatch (denied or refused) is not awaited.
A waiting call observes parent Stop and its deadline within 10 ms, and a batch
Stop wakes it at once; it then settles (cancelled or deadline-exceeded) without
entering its handler. Declared timeouts and the human-wait exemptions are
unchanged: every callback still runs through `execute_tool_pipeline`, which
applies them per call. An
explicit `parallel_tool_names` keeps the read-qualified scheduler for callers
that ask for it; the two selections exclude each other, and an archive that
predates the field refuses the configuration before any provider or tool
effect. Because this mode always settles the model's declarations,
`tool_order` names model call IDs even when a recycled ID was reminted (see
"Recycled model call IDs" below).

**Alternatives rejected:** computing ordering keys in Rust (file identity
needs the host's root resolution and symlink rules, so a second copy would
diverge); ordering in the gateway alone (it cannot tell a denied or refused
predecessor from one still in flight, so a successor could wait forever, and a
Stop while waiting would need a fabricated result); sending every callback the
batch membership (a new handler port for information the settlement already
carries); keeping the ordered lane for writes (the owner decision).

Known limits: native approvals are still decided one at a time, in call
order, on the exclusive control slot before the round dispatches, so a pending
human decision delays the start of the whole round rather than only its own
call.

Measurement (`/tmp` harness through a built archive, stdio host, gateway
default Auto approval and the canonical pipeline; handler replaced by a 0.5 s
sleep; median of three rounds): 4 writes to different files 2.018 s → 0.502 s,
8 writes 4.052 s → 0.507 s (peak overlap 1 → N); 4 and 8 writes to one file
stay ordered (2.017 s and 4.046 s, peak 1). Specs: Rust `tests/tool_scheduler.rs`
and `tests/agent_stdio.rs` (`concurrent_*`, waiting-successor Stop and deadline),
`tests/agent_core/test_native_process.py` (settlement ACK),
`tests/tasks_pkg/test_native_gateway_concurrent.py` (including unordered
commands) and the installed
`tests/tasks_pkg/test_native_parallel_writes_installed.py` (N slow writes take
about one write; writes to one file keep call order).

## Native application approval composition

An explicitly read-qualified native composition still uses the live write and
ordered-state classification: only admitted read names overlap there.
Scheduling metadata (the qualification and the settled call order) supplies
neither approval nor tool visibility. Original model occurrence IDs and argument
proofs must both match the settled response before execution; equal arguments
do not make two model occurrences interchangeable.

Recycled model call IDs: when the gateway settles the model's declarations, a
native decision precedes pipeline admission. A provider that repeats a call ID
(positional `{tool}_{index}` IDs) made admission remint it after the receipt
had been bound to the old ID, so the write fell back to a human decision
(120 s, then Stop). `NativeGateway.prepare_response` applies admission's own
remint rule first (`tool_dispatch.api.repair_prepared_call_ids`). Callbacks
and checkpoint records keep naming the model's ID; the canonical row, receipt
and effect use the admission ID. Alternative rejected: carrying a receipt
across the remint inside admission, which cannot tell this occurrence's
receipt from a stale one under the same ID. Known limit: a registered child's
file-batch recovery refuses a batch whose model reused an earlier call ID,
because its persisted effect carries the admission ID. Spec:
`test_recycled_model_call_id_keeps_its_approved_identity`.

Concurrent pipeline invocations own separate settlement/envelope carriers.
Shared result caches, call-ID receipts, unchanged-result receipts and search
accumulator budgets publish under a task-local lock; program input receipts use
their existing owner with a separate publication lock. No such lock covers tool
execution. Cache compaction/discard compares the exact observed receipt so an
older call cannot replace a newer result. Progress hashes are computed outside
the lock and merged atomically; closing the carrier prevents later publication.
Success, failure and Stop join every admitted callback before terminal delivery.

`NativeGateway` uses the application's canonical decision gate when no explicit
`decision_policy` is supplied. `authorize_prepared_tool_call` admits one already
parsed occurrence through the same task partitions, Auto/Manual exceptions,
Git guard, delegate and human gate as ordinary dispatch. Automatic exceptions
mint the existing `auto_write_mode` receipt; human, delegate and Git decisions
retain their distinct authorities. It executes no handler. Execution consumes
the exact prepared occurrence and its unused receipt through the normal
pipeline, preserving later hooks and authority checks without another parse or
human prompt. An explicit trusted decision-policy port remains available.

Native round delivery supplies factual round identity. Private prepared carriers
join the existing bounded pending-approval record; arguments and carriers are
charged before the gate and rechecked after canonical argument rebinding. Task
tool rows are borrowed. Worker metadata mutations use a short synchronous lock;
publication, decision waits and handlers run outside it. Cancellation joins the
actual worker and withdraws its row/grant. Terminal projection first withdraws
accepted grants not consumed by execution, refusing a still-pending callback.
Denied or faulted decisions execute nothing and preserve their settled tool row.

Problem: native writes required a separate caller policy and could not enter the
existing application approval lifecycle. Decision: expose decision/withdrawal
ports from the same tool-dispatch authority and reuse its parsed occurrence.
Alternatives: duplicating Auto/Git/human rules diverges; treating all native
writes as preapproved bypasses policy; reparsing creates duplicate tool cards.
This supplies native application composition, not production default selection.
Verify native gateway Auto/Manual/denial, actual approval-owner isolation,
cancel/pressure withdrawal, unused grants, hook refusal and installed native
application tests across disposable storage authorities.

## Approval delegation (`set_approval_delegate`)

The orchestrator may register a task-scoped, natural-language approval policy
through `set_approval_delegate`; a call that would reach the human
write-approval gate is then judged first by a bounded, tool-less adjudicator
child invocation against that policy (`lib/tasks_pkg/approval_delegate.py`).
The adjudicator is a third receipt authority (`agent_adjudicator`, beside
`human` and `auto_write_mode`): an approve binds a single-use receipt to the
exact call, a deny settles the call rejected with the reason returned to the
orchestrator, and any undecided, malformed, or timed-out verdict falls
through to the ordinary human gate. The delegate never widens the gate:
`auto_approval_tools` remains the only Auto exception, destructive-command
analysis still runs first, child invocations are never adjudicated, the
policy dies with its task and is not inherited, wildcard scopes are rejected,
and `set_approval_delegate` is stripped from sub-agents
(`SUB_AGENT_DENYLIST`) and read-only waves (`READ_ONLY_AGENT_EXTRA_BAN`).

## Exact settlement and identity

Explicit task `toolSpecAllowlist` and `toolSpecDenylist` select registered
`ToolSpec.key` groups, not individual function names (`project` owns
`run_command`). Unknown keys or malformed
lists fail before registry builders and provider dispatch; the turn clears its
tool authority and reports the configuration error instead of continuing
text-only. An empty allowlist still selects no groups; absent/null allowlist
leaves ordinary capability gates in charge. Known keys never override owner,
plugin, role or capability gates. Explicit caller-provided tool schemas and
already-authorized child invocation tools retain their separate assembly path.

Problem: reading compatibility `tools` schema arrays as settings failed before provider entry.
Decision: use the shared flag normalizer, preserving declarations and dotted policy. Rejected alternative: dropping valid caller tools.
Verify `test_tool_gateway_contract_assembly.py`: protocol translation, exact contracts and programmatic on/auto/off.

**Problem:** silent filtering can remove tools required by a long experiment,
or ignore a misspelled denial while the model continues spending. **Decision:**
validate both selections at the registry owner and propagate their typed error
through the task assembly boundary. **Alternatives:** automatic function-name
translation could grant an entire write-capable group unexpectedly; text-only
fallback changes the requested task. Neither is used for explicit policy errors.

A tool call is settled exactly once, including cancellation and failure. The
owner's explicit abort also vetoes reusable-cache delivery before execution. The
runtime distinguishes transport failure, invalid arguments, unavailable tool,
permission denial, handler failure, and user abort. Repair is limited to
syntax/shape problems and cannot silently change the requested capability.

Handler presentation is provisional until execution returns and deadline
decisions settle. Problem: an exception after a handler's `done` update kept a
successful card and audit, while cached failures prevented a fresh observation
on a later call. Decision: the common executor corrects the verdict and shares
its effect-recovery error between presentation and model delivery; canonical
settlement evicts non-success observations and emits the execution outcome
audit once. Proven admission refusals may still audit before dispatch.
The pipeline marks its ownership on each round before dispatch; direct executor
consumers (Paper, Timer) audit on executor exit instead of handler presentation.
Alternatives rejected: rewriting exception text cannot correct cached or
persisted state; retrying automatically could duplicate an uncertain write.
Each subsequent call still passes normal authority and recovery admission.
Verify `tests/tasks_pkg/test_tool_outcome_finality.py` for legacy/V2 delivery,
late exceptions, unknown writes, timeout attribution and successful read retry.

**Exact failure text.** Problem: the common error projection re-escaped multiline
diagnostics and already-formatted partial results inside JSON, consuming context
again. Its observation reconstruction also omitted retained error items.
Decision: `result_projection_text.py` owns the existing gateway's Unicode-length
text framing. The declared error policy may place `summary` after a compact JSON
metadata line when the complete representation is smaller in UTF-8. Error codes,
retryability, next actions, items, retention references and cursors remain in
metadata; short results and unsafe control text keep their original JSON.
The error reader requires an exact body length, and owned observations retain
every item. Source text cannot establish a canonical failure verdict.
Alternatives rejected: clipping diagnostics loses recovery evidence; changing
only the artifact caller leaves other failure paths re-escaping their results;
dropping the error wrapper loses the admitted execution verdict. Verify
`test_error_text_projection`, canonical pipeline, outcome and timeout suites.

**Completed speculative occurrences.** Problem: excluding a failed fetch from
reusable cache discarded an already completed read, so formal dispatch issued
the same request again, including after a server wait hint. Decision:
`tool_dispatch/_prefetch.py` carries the domain source result in the existing
bounded task cache under a separate occurrence key. It binds the physical task
and announced row, principal, conversation/Turn/attempt/world, call ID, arguments,
caller, user question, execution configuration and tool contract before IO.
Project sources also retain the read-start generation. The normal identity-repair owner may remint a
recycled correlation ID only after verifying this same occurrence. Equal arguments
or a copied row never authorize consumption by another call.

The ordinary parser, decision gates, hooks, budgets and executor still run. A
reusable result hit is evaluated on the call's own worker only after approval,
the post-approval Stop check and pre-hooks, and after live dispatch authority is
re-proved; a matching occurrence then takes priority over reusable observations.
Before submitting speculative IO, the accumulator preflights the task owner,
any prior typed user-action requirement, the exact approval receipt and
confirmation policy, and finite/prepared execution fences. An attended, manual,
unavailable, child, revoked or otherwise unproven approval decision is deferred
to the ordinary worker; a confirmation tool is speculated only with an exact
live receipt, so Auto mode still waits for its formal automatic receipt. A project
Worker's existing dispatch admission still runs at the start of that worker,
before its handler or provider. These are the same approval/user-action/
dispatch authorities the worker uses, not another permission state machine,
and no provider request precedes them.
The admitted domain handler consumes its source result once and uses its existing
formatting and effect-recovery owner. Search is stricter: a streamed search result (success,
empty or partial) is published as a one-use occurrence, consumed by the formal
occurrence and never retained under its argument key, so a later independent
search can observe service recovery. A speculative call whose contract is
reconcile-class or write-like, whose task has finite execution limits, or whose
pre-hooks include an extension hook that cannot be safely evaluated before IO is
deferred to ordinary dispatch; the fixed read-only streaming set remains
prefetchable when no such condition holds. Hooks run once, on the formal worker,
so speculation neither repeats them nor lets cached evidence bypass them. This preserves unknown-effect operation evidence and
all successful members of a partially failed batch. A newer concurrent success
is retained: publication invalidates only the reusable receipt observed at read
start. Rejected/aborted settlement, provider restart and orphan retirement drop
unused receipts. Normal stream-worker shutdown preserves completed handoffs for
the following dispatch. Consumption checks cancellation and closed result
collection even when the receipt was already withdrawn; settlement never grants
permission for another source request. Capacity eviction or invalid identity falls through to
normal dispatch. These transient receipts never survive restore or become retry
authority; later calls can observe service recovery. A Stop before adoption
withdraws the speculative result and never refetches it; a streamed-search
worker failure is carried to the formal occurrence as that occurrence's failure
instead of being replayed as another request. These rules add no TTL, retry
count, threshold or parameter-addressed sharing of error results.

Alternatives rejected: admitting failures to argument-addressed cache masks
later recovery and conflates distinct calls; formatting a final failure before
executor entry loses its admitted operation evidence; a second unbounded result
registry would add retention and synchronization owners. Verify
`test_prefetch_occurrence_handoff.py`, streaming/source-binding, call-ID repair,
cache-generation, outcome/cancellation and installed native execution neighbors.
The controlled root-loop fixture delivers a failed read to the next model round
before a distinct successful retry. A local 503 with `Retry-After: 3600` now uses
one request across prefetch and formal dispatch, instead of two.

Resource measurement: the existing probed cache capacity and lock remain the
only retention owner; no worker or persistent state is added. In a local fixture
with an explicit 16-entry capacity, 1,000 publications of about 32 KiB retained
524,208 payload bytes, 535,956 traced bytes in total, and 360 traced bytes after
clearing the cache. Median lookup time was 0.6 μs with no pending occurrence and
14.1 μs with matching identity. These are synthetic local retention/lookup
measurements, not production throughput claims.

**Admitted fetch batch completeness.** Problem: the ordinary fetch handler silently
truncated `urls` to ten entries although the canonical schema declares no such
limit; streaming and Paper already retained the full batch. Decision: the handler
preserves every admitted source through the existing demand executor, including
partial failures. The executor's existing resource
policy owns worker reuse and demand; the handler adds no independent count gate.
Alternatives rejected: clipping prefetched records discards already obtained
source evidence; adding a schema limit would restrict the advertised capability.
Verify `test_fetch_batch_completeness.py`. The
controlled 13-URL fixture now makes 13 requests and retains 13 source records,
instead of silently issuing ten. Both legacy and V2 runs reached 13 active source
entries on the fixture host through the existing executor. This measures admitted
work and demand response, not production throughput.

**Settled result publication.** Problem: a worker returning after the parallel
deadline could overwrite result cards and emit new handler frames after the
timeout already reached the model. Decision: common result settlement revokes
that occurrence's handler presentation through its existing runtime context.
The shared publication fence protects bounded result mutations and event
admission; enclosing invocation fences remain in force. A worker entering
after collection closed never enters its handler. Late success or failure
cannot replace the frozen result, verdict, timing or outcome audit.
Resource ownership remains registered until worker exit; closing presentation
does not join an observer, prove that external effects stopped, or grant retry.
Alternatives rejected: preserving only the status still permits contradictory
body text; joining an uncooperative handler removes the finite pool deadline;
discarding its runtime context loses cancellation and cleanup ownership.
Verify handler-entry, display-preparation and late-return races in
`tests/tasks_pkg/test_tool_outcome_finality.py`.
The fence lives on the active tool context, with no new worker or global
registry. The process-local closed marker is stripped by the common storage
projection while effect evidence stays intact. A CPython 3.12.13 allocation
sample of 2,000 active contexts measured about 171 bytes per fence; separate
100/1,000/2,000-cycle create/close/unregister samples each retained 208 traced
bytes and zero active contexts. The durable round projection added zero bytes.

**Result collection recovery.** Problem: an omitted completed Future discarded
an available executor receipt and the final fallback claimed the tool was
unknown. Decision: the pipeline harvests missing terminal Future receipts before
ordered replay, using the same recovery path after a collector deadline. It
neither waits again nor re-enters handlers, and an already collected verdict
always wins. Canonical capture, result budgeting, search accumulation and ordered
model delivery keep their existing owners. If no receipt can be recovered,
`tool_result_missing` identifies a collection failure without asserting tool
absence or changing effect evidence. Retry guidance uses the existing
`ToolContractV2.effectRecovery` policy; missing, contradictory or changed
execution evidence requires outcome inspection. Every new call still passes
normal authorization, and independent work may continue. Alternatives rejected:
repeating the handler may duplicate effects; interpreting a missing result as
tool absence sends the model toward the wrong repair; treating all missing
results as safely retryable invents execution authority. Recovery borrows the
current invocation's Future/result maps and adds no pool, retained registry or
durable metadata. Verify `tests/tasks_pkg/test_tool_result_collection.py` for
original success/failure, sibling ordering, search evidence and recovery policy.


Root MCP authority refreshes before each request through ordinary owner/policy
assembly on detached carriers. Only names in the root's initial MCP candidate
or executable surface can return; catalog and execution contract/namespace
metadata publish together. Provider discovery policies/counts stay frozen so
revocation cannot turn searchable tools into eager wire declarations.
Non-MCP grants and frozen wire remain unchanged.
Child and project-dispatch scopes never rebuild the root inventory. This avoids
latching an empty startup catalog after asynchronous MCP connection, and removes
revoked grants without treating durable declarations as authorization.

Shown MCP tools are visibility, not execution grants. MCP tools are search-only,
so a name the task's `search_tools` disclosed (or an older wire schema still
shows) is the evidence. If such an exact MCP name is absent from its live
executable catalog,
ordinary ingestion settles it as `tool_unavailable` with
`reason=declared_without_live_authority`, `declared=true`, and
`executable=false`. It runs no handler and incurs no hallucination streak or
autopilot hallucination penalty. Unknown MCP names still follow ordinary
hallucination rejection; an empty live catalog remains deny-all. Reconnection
or restored permission must rebuild live authority before the call can proceed.
The receipt identifies the membership mismatch, not an inferred outage cause.

**Problem:** cache-stable MCP wire declarations can survive disconnect,
discovery failure, or permission removal; using execution membership alone to
label names fabricated misdiagnoses model calls. **Decision:** classify exact
wire-declared/live-absent names before generic name repair, retaining both
membership facts in the refusal. **Alternatives:** unioning declarations into
the execution allowlist revives revoked grants; admitting arbitrary `mcp__`
names bypasses exact membership; rotating frozen wire breaks prefix stability.
Verify assembly → refusal → recovery in
`tests/mcp_protocol/test_mcp_declaration_lifecycle.py`.

**Declaration slot encoding.** Problem: the frozen wire lives in conversation
settings, and every catalog page, list, get and Turn settlement reads the whole
header. As JSON text (live mean 10.7 KB, maximum 32 KB) it pushed 397 of 533
native headers past the 8 KiB inline entity value bound, so a cold sidebar
catalog page made one blob read per header (live mean 6.3 ms against 0.25 ms
inline, over 16k payload segments on the shared volume) to project four
settings keys. Decision: version-2 slots keep identity/reset semantics and
store the exact wire JSON text zlib-compressed and base85-encoded; version-1
text stays readable. One fail-soft post-ready pass per writer process
(`start_legacy_slot_compaction`) re-encodes owned and copied version-1 slots
through the existing settings snapshot CAS, leaving `updated_at`, `rev` and the
decoded wire unchanged. Seeded from the live headers, blob-backed headers fell
to 50 and catalog blob reads from 806 to 96 per page; wires whose compressed
form still exceeds the bound stay correct but blob-backed. Alternatives
rejected: a separate body record outlives conversation purge on both backends
(the lifecycle-free records already rejected for this authority); an engine
catalog projection index needs a native format change and backfill; dropping or
reselecting the wire breaks prefix stability. Verify
`tests/storage/test_mcp_declarations.py` on SQLite and native lanes.

Retries of side-effecting tools require an idempotency contract. The generic
LLM retry loop must not replay a completed write, webhook, browser action, or
human-guidance resolution.

**Error recovery guidance.** Problem: a blanket "stop and report" can end useful work, while "retry" after interrupted execution can repeat effects. Decision: the common typed-error fallback scopes recovery to the failed operation, asks for outcome verification before repetition, and allows independent authorized work. `retryable` alone is neither replay authority nor a task-stop instruction. Owner-specific advice and error codes retain precedence. Command watchdog and restart receipts preserve partial output and describe unconfirmed effects; an absent process and exit receipt do not prove failure before execution. Custom-tool timeouts, transport failures and rejected oversized results likewise require outcome inspection. A result rejection does not undo the tool operation. JavaScript failures after child calls prefix specific authoring advice with effect reconciliation and retained-input reuse, in both program entry points and before the bounded hint can truncate it. Missing retained inputs explain the evidence gap; byte-budget failures recommend smaller retained-input groups or artifact pages, never source re-execution. Alternatives rejected: treating all failures as retryable weakens duplicate-effect protection; blanket aborts discard independent progress. Cancellation, admission and settlement policy remain with their existing owners. Runtime failures suggest environment repair or available direct tools; cancellation advice never asks to resume execution.

Problem: a failed read's unconditional query-cache eviction could erase a
successful concurrent read. Decision: each invocation retains the exact receipt
it published under the shared receipt lock; failed settlement withdraws only
that receipt if still current. Successful compaction also carries the producer's
exact receipt; failed results never rewrite a success. Alternatives rejected:
argument or body equality cannot establish
receipt ownership, including when a successful document contains error-shaped
JSON. No task-wide receipt history is added. Verify settlement/cache tests and
the ordinary timeout/outcome-finality ladder.

`execute_tools` receipts key call ID with canonical arguments, model round, and
world version because a provider may recycle a positional call ID. A proven
redispatch of the same gateway occurrence may reuse its receipt; changed calls
execute, and a cached failure retains its failure verdict. The task-local table
evicts oldest entries beyond 256.

**Nonretryable batch failures.** Problem: a generic `partial_failure` wrapper
hid explicit child error classifications from the shared failure breaker.
Decision: a nonempty batch whose children all settled as error/rejected with
typed `retryable: false` errors publishes `tool_batch_failed` through the
existing error envelope. The normal compact receipt view preserves each
child's code and recovery advice; original canonical children remain available.
The unchanged operation participates in the existing bounded failure streak,
while corrected arguments or independent work remain possible. Success,
retryable, untyped, delegated and aborted children prevent this aggregation.
Alternatives rejected: treating any failed child as a terminal batch would
stop useful mixed work; recursively interpreting arbitrary JSON would turn
source documents into execution policy. No child is re-executed to classify
its result. For this typed batch failure, shared operation fingerprints omit
only `calls[].call_id`, the gateway's correlation field; child order and
business arguments (including an argument named `call_id`) remain significant.
Otherwise a new response ID would disguise an unchanged failed operation.
Ordered child codes live in `items[0].failureCodes` and participate in that
fingerprint, so a newly observed failure cause starts a new recovery attempt.
Missing, malformed or incomplete cause identity fails open instead of proving
an unchanged failure; the outer error and child recovery advice still apply.
Verify `test_gateway_failure_recovery.py` with root/native progress,
delivery-budget and mixed-result neighbors.

Call IDs are correlation tokens, never conversation- or process-global
execution identities. Fresh assistant batches repair blank or recycled IDs
before history is committed. Each dispatch indexes earlier/enclosing IDs once,
excluding its current assistant carrier and current round. Settled content
belongs to one pipeline invocation and leaves scope after its aggregate-budget
barrier, including across nested gateway dispatch.

**Handler receipt admission.** Problem: a handler could return another call's
ID or a malformed result, allowing sibling output to be overwritten or a
returned effect to be acknowledged without a usable receipt. Decision: the
common executor validates the three-field result, exact dispatched ID and
boolean search flag before acknowledging return or exposing content to cache
and settlement. Invalid receipts fail the owned occurrence, withhold their
payload and retain the existing effect-recovery policy. Non-replayable writes
remain unknown and require reconciliation; other invalid receipts report
`tool_result_invalid` with adapter-repair guidance. A valid empty content value
remains success. Alternatives rejected: rewriting a foreign ID invents
provenance; gateway-only checks miss direct executor consumers; retrying the
handler can repeat effects. Ordinary approval and cancellation still apply.

Every ordered position inside one provider response executes and settles
independently, including exact twins, after provider-response admission. Duplicate IDs are reminted rather than used to collapse siblings. The narrow routing-repair exception applies when
the same response has an `execute` or legacy `execute_tools` batch carrier: post-authority direct calls
donate canonical name/argument identities, and matching `calls[]` children are
consumed FIFO with a `delegated` receipt. Same-channel twins, changed arguments,
different responses, and JavaScript programs remain independent. Malformed
occurrences receive typed rejection and never borrow a sibling. Historical
consumers pair only an adjacent assistant/result run by ID occurrence;
ambiguity fails closed.

**Provider occurrence preservation (2026-10-21).** Problem: the response-signature guard collapsed equal tool inputs at different positions, so two append writes became one action, native prepared siblings lost their recovery identity, and client-side stream termination discarded terminal usage. Decision: every response position remains an independent occurrence through Python/native stream assembly, final parsing, execution and durable receipts. Equal names, arguments, caller metadata or provider IDs cannot establish retransmission. Only a repeat recognized within the same stable stream slot may suppress repeated transport bytes; ambiguous IDs are reminted by the common dispatch owner. Python, native providers and gateway children share this rule. Existing argument/authority checks, declared response byte/position limits, task execution budgets, cancellation and stream-completion classification continue to apply. An interrupted response cannot become complete merely because its arguments parse. Alternatives rejected: bypassing collapse only in the native gateway leaves other paths lossy; increasing the signature threshold still changes valid actions; synthesizing duplicate results invents effects and recovery evidence.

Migration: `TOFU_TOOL_CALL_FLOOD_HARD_CAP` is retired and ignored; remove it from deployment configuration. The native v1 `identical_tool_limit` field and constructor argument remain accepted with their historical validation range (2..4096, default 32), but no longer admit or reject response occurrences. Generated compatibility constants and the explicit legacy `FloodGuard` library helper remain for source compatibility; live provider parsers never invoke it. Historical `ProviderToolCallFloodError`/`ToolFlood` envelopes retain their request-scoped classification and automation fence. New responses emit neither `_flood_collapsed` nor `_flood_salvage`. Verify `test_tool_call_flood_admission.py`, `test_streaming_and_prefetch.py`, Responses translation, native `tool_policy`/`tool_assembly`/HTTP tests, and actual native file-recovery tests against both stores.

Native program parents receive a task-unique canonical ID while retaining the
provider token as diagnostics; outputs and children bind only to one active
occurrence. Client-mode custom-tool waits key by `(taskId, callId)`, never
replace an existing waiter, and accept only the first resolution across
response, timeout, and cancellation races.

**Delegated receipt replay.** Problem: cold history and Continue can promote a
child audit receipt to an assistant action even though the gateway result
already contains that receipt. Decision: the shared causal replay scanner
omits an internal `execute_calls` or `execute_program` child only when an
accepted adapter container of the same attempt/task/LLM round lists it. The
child must carry result evidence, its `toolCallId` must match the listed
`call_id`, and a listed `resultId` must match `toolResultEvidence.resultId`.
`gateway_result_children` (`lib/tools/gateway_result_projection.py`) reads the
container's canonical JSON and model-only length-framed result; an untruncated
artifact `summary` can also prove coverage. Unknown scopes, unproven receipts
and independent model calls are not suppressed. A missing parent result is
still a causal gap. Coverage state lives for one scan; omission only affects
model input, never durable child audit, effect or checkpoint records.

Thin segments retain order and projected call, prose and result payloads but
not execution provenance. Rehydration binds the co-persisted occurrence (not
an embedded mirror) before model reconstruction overlays those payloads on its
round envelope. Both segment and direct replay then use the same causal
scanner; coverage is checked against the result actually projected. Otherwise
a child becomes an extra call, breaking a valid Responses order witness or
silently sending false history on other wires. Version 3 of the derived replay
policy refuses older continuation/compaction views rather than reusing an
already misprojected sequence; the next request rebuilds from authoritative
Turns without changing their data. Alternatives rejected: filtering by tool
name, position or argument equality erases independent actions; ignoring a
Responses mismatch accepts stale native state and does not repair other wires.
Specs: `tests/tasks_pkg/test_delegated_receipt_replay.py` and
`tests/model_routing/test_model_replay_stability.py`.

The gateway remains protocol-only in durable activity. Its terminal payload is
decoded from sparse canonical `toolContent`: validation failures project as
warning-level skipped child rows, while an executed child's lifecycle owns its
typed V2 code, message, and next action. The wrapper is not rendered twice.

## Project-dispatch execution admission

`project_dispatch.scope.admit_tool` is the single admission of a dispatch task in
every executor: pipeline batch admission, the serial executor
(`executor/_execute.py`) and streaming prefetch
(`StreamingToolAccumulator._execute_one`). The batch validates the grant once and
hands that `DispatchAdmission` to its calls' executors, whose gates decide from
it; each call's tool intent then validates live before the handler
([PROJECT_COORDINATION.md](../PROJECT_COORDINATION.md#one-live-validation-per-tool-batch-admission)).
Each executor calls it before the
Coordinator/Delegate role policies, approval, custom tool environments,
speculative effects or handler resolution, and it never reads the catalog, so a
missing or stale catalog projection cannot admit a tool. It is default deny in
every mode (consult, files, project, coordinator): an ungranted name, any custom
tool environment, or authority that cannot be re-established (lost grant
carrier, revoked or rebound grant, unreadable record) raises
`ToolAdmissionRefused`, which settles as failed `tool_call_rejected`. Only a
cooperative Stop (`task['aborted']`) keeps its cancellation. A prefetch refusal
only defers the call; the pipeline then refuses it and fails the turn.

The one task-local tool port that is not a custom environment is a swarm
worker's `lib.swarm.agent.RunArtifactTools`: it serves only its run's artifact
tools from the run's in-process store, resolves every other name through the
parent's own environment and passes that environment's flag and handoff
attributes through unchanged ([custom tools](../CUSTOM_TOOLS.md#3-the-inverted-handler-lookup-the-one-core-change)).
Admission pins its exact type and refuses it when it inherits any environment.
`scope.granted_tools(profile)` is the single
admitted-name set of the executor admission, the live tool ledger
(`admission.bind_account`) and stored-record validation: a grant that holds
`spawn_agents` also holds the artifact tools its runs give their children
(`lib.swarm.tools.ARTIFACT_TOOL_NAMES`), and no grant holds them without it.

Problem: the serial executor ran the Coordinator role policy first. That policy
resolves the dispatch continuation and folds any lookup failure into a
model-visible "Coordinator policy unavailable" result, so a Worker whose grant
carrier was lost or revoked continued its turn under the wrong role's refusal,
a racing Stop of a Coordinator continuation became that soft result, and its
ungranted calls became soft denials. Streaming prefetch never ran dispatch
admission: with the request-owned contract documents absent it treats the call
as legacy-permissive, so a consultation (no tools) performed `fetch_url` or
`web_search` network effects before the pipeline refused the call. The files
custom-environment refusal was a plain `AbortedError`, which settles as a user
Stop. Decision: one typed boundary, called first by every executor.
Alternatives rejected: relying on catalog or contract filtering (a projection,
not authority); disabling prefetch for dispatch tasks (drops the latency win of
project Workers and leaves the serial ordering wrong); teaching the role
policies to tolerate dispatch errors (two authorities, and the soft-result path
remains).

Problem: project Workers may spawn agents, and those children borrow the
Worker's live grant, but `SubAgent` installs its artifact handlers as
`task['_tool_env']`, so each child's first tool call was refused as a custom
environment and the child failed. The artifact tools themselves were in no
grant (they never appear in a catalog), so the ledger and record validation
would refuse them as well. Decision: a typed first-party port plus one
derived name set for all three gates. Alternatives rejected: admitting any
child environment (an inherited custom environment would shadow admitted
tools); writing artifact names into newly issued Worker grants (existing and
resumed grants keep failing, and the Worker's own ceiling grows); denying
`spawn_agents` to Workers (contradicts their ordinary-conversation capability
boundary in [PROJECT_COORDINATION.md](../PROJECT_COORDINATION.md)); exempting
artifact calls from the ledger (unaccounted calls on a second path).

Specification: `tests/project_mod/test_project_dispatch_executor_admission.py`
(each mode with the catalog removed: ungranted name, custom environment,
removed carrier, Stop, prefetch; a Worker's swarm child running an ordinary and
an artifact tool; child admission with and without `spawn_agents` and under an
inherited custom environment).

## Child process environment

Commands and MCP validate string-only, NUL-free mappings at launch and resolve
executables using the environment actually passed to the child. MCP server
configuration overrides inherited values before readiness checks; an explicit
PATH is its search boundary. Missing tools fail visibly rather than triggering
installation. Built-in commands execute the platform shell from `lib.compat`,
not the shell named in the launcher's ambient SHELL variable. Native pipelines
remain supported; approval, authenticated-download and workspace guards remain.
`lib/tools/process_environment.py` owns mapping validation, installed CLI discovery,
persistent cache defaults and resolution against the final child PATH.
`lib/mcp/stdio_environment.py` assembles the configured MCP mapping before
launcher readiness checks; `lib/project_mod/run_command.py` keeps command
credential admission and workspace Python selection. No caller mutates the
server environment or evaluates login-shell startup files.

Vault credentials selected through `credentials` reach only the child; their
exact values never reach model-visible output. `_CommandRedaction` activates at
the injection seam with the resolved `credential_env` and replaces each value
with `[redacted credential: NAME]` in the returned text, in `on_chunk`
progress, in the bounded capture before its head/tail cut, and in
`_format_run_output`, the formatter every run_command and background-command
result passes through. A per-stream redactor holds back only a trailing piece
that could still begin a value, so a value split across reads is replaced
whole. A recorded background wrapper keeps the values active in its worker's
private context, where the result is rebuilt from the record files. Problem: a
command printing `$GITHUB_TOKEN`, or a tool echoing an authenticated URL, put
the secret into tool results, progress events and transcripts. Decision:
exact-value redaction at the injection seam, before capture and truncation.
Alternatives rejected: pattern-based secret detection (heuristic: misses opaque
values, redacts non-secrets); redacting only the final text (the capture cut or
a chunk boundary leaves a fragment); a process-global registry of injected
values (redacts other commands' output and keeps plaintext for the process
lifetime). Known limit: exact values only, not encoded forms (base64,
URL-escaped); the write-time redaction below also covers URL-encoded forms of
every known credential, injected or not.


A background command's record files hold raw output, and a result rebuilt from
them after a server restart (a command that finished or died while the server
was down, or one reattached and settled later, including its `poll` and `kill`
results) has no in-memory values. `record.json` therefore keeps `credentials`:
each selected vault entry name with an opaque write revision (a digest of the
entry's ciphertext; every write re-encrypts under a fresh IV), read at launch
before the worker resolves the values. A result rebuilt without the launching
worker re-resolves the values from the vault only while every revision is
unchanged (`resolve_recorded_run_command_env`), proving they are the injected
ones; a reattached watcher resolves once at reattachment. An entry deleted,
changed or undecryptable since launch withholds the retained output behind
`Output withheld (credential_unresolvable): …`, and a record without
`credentials` (written before they were recorded, or unrecordable at launch)
behind `Output withheld (credential_record_missing): …`; both keep the exit
status, and a vault read failure leaves the record for the next recovery sweep.
The record read redacts before its 200 KB head/tail cut and drops a fragment at
either cut that could belong to a value split by it. Problem: recovered
results delivered injected secrets into conversations. Decision: names and
revisions in the record, values re-proven at read, fail closed otherwise.
Alternatives rejected: persisting values or a reversible encryption of them (a
second secret store beside the vault); names alone (a rotated or deleted entry
leaves the old value unredacted); a digest of the value (offline-guessable for
low-entropy secrets); delivering records without evidence unredacted.
Verification: `tests/project_mod/test_run_command_credential_redaction.py`.

**Known credentials are redacted at write time.**

`lib/tool_results/credential_redaction.py` replaces every *known* credential value with
`[redacted credential: <label>]` before Tofu persists or re-shows it. The known
set is exact: every credential-vault entry value (label: its environment
variable, e.g. `GITHUB_TOKEN`) and every provider key in `server_config.json`
(`providers[].api_key`, `providers[].api_keys[]`, `mt_provider.api_key`; label
`provider <id>`), plus, for an explicit owner, every model-routing v2 credential
key of that owner (label `model-routing <credential_id>`; enabled or not; the
`api_key` of a `tofu.credential-secret/v1` envelope or a raw `api_key` secret).
Those keys exist only as sealed per-owner secrets (e.g. the sankuai AppIds added
in Settings), so they are read through the model-routing owner's own decrypting
read, `lib/model_routing/known_secrets.owner_credential_keys(boundary)`; nothing
else decrypts them for redaction. The owner is always explicit: the task owner
(`task_user_id`) at settlement, the client's bound owner in `storage.v2`, and
the payload's own `owner_user_id`/`user_id` in the multi-owner SQL `storage.v1`
channel (a command naming no owner gets the owner-independent set). OAuth providers are skipped (their `oauth-managed` entry is a
sentinel), and values under 8 characters are not credentials but placeholders
(`EMPTY`, `none`) whose replacement would rewrite ordinary text; that floor is a
correctness rule, not a tuning knob. Each value is matched raw (which covers
`Bearer <value>` and any other prefix) and URL-encoded (`quote`, `quote_plus`).

Two seams apply it:

- **Storage writes.** `StorageClient.command` (SQL `storage.v1`) and
  `StorageV2Client.command` (native `storage.v2`; in Rust
  `tofu_storage_client::StorageV2Client::command` through its installed
  `CredentialRedactor`, which reads the same vault and `server_config.json`
  and reads an owner's model-routing keys through `ModelRoutingKnownSecrets`,
  a read-only port of `owner_credential_keys`; with no redactor installed it
  refuses payload commands)
  redact every string in the command payload, so tool results, task events, Turn projections, task
  checkpoints, tool-result artifacts, swarm/worker results and every other
  durable record carry the marker. Payloads with no known value pass through
  as the same object. Credential authorities store only ciphertext
  (`model_routing.secret.*`, `provider.*`), which cannot match.
- **Tool settlement.** `_settle_tool_result` redacts the result after post-tool
  hooks through `posthook_result`, so the `role: tool` message, the
  `tool_complete` event and the round's stored content are redacted in the
  same round: the model never sees a raw known value in later rounds, whether
  it came from a shell command, an MCP server or any other tool.
- **Large-result spool.** `ToolResultArtifactWriter` writes its private 0600
  spool through `KnownCredentialRedactor.redact_stream`, which holds back the
  last `longest - 1` characters (and any match crossing that cut) until more
  text or finalization decides them, so a key split across output chunks never
  reaches the file. The capture digest (`sha256`) stays that of the raw output.

Matching is an aligned-block filter plus exact verification, and the redactor
holds no plaintext (the model-routing owner forbids a plaintext cache; vault
values get the same treatment). Per variant it keeps the length, a keyed
BLAKE2b digest (random key per build) and the marker, and it indexes the
built-in (SipHash) hash of every `b`-substring of every variant with its
offset. With `b` = half the shortest variant (rounded up), every occurrence
fully contains one of the text's aligned `b`-character blocks; one pass hashes
those blocks and intersects them with the index, each hit names a candidate
start that is verified by digest, and accepted matches are replaced longest
first. The scan is `len/b` hash operations whatever the number of keys.

Within one `redact_value` traversal, repeated references to the same exact
built-in `str` reuse its redacted result under that redactor snapshot. The
input/result identity table lives only on that call's stack; neither the
redactor nor any source cache retains it. Holding the original input in the
table prevents identity reuse during traversal. Containers are still walked
at every occurrence, and string subclasses retain their independent calls.
Every later traversal resolves current source identity again; rotation, owner,
tenant, request-authority and source-failure rules below are unchanged.
Problem: an ordinary phase snapshot and its carried event share their detail
string and scanned it twice. Decision: eliminate only that second immutable
string scan, not source checks, lock acquisition, freezing or wire encoding.
Alternatives rejected: cross-call memoization (stale source/authority verdicts)
and mutable-container memoization (no immutability proof). The small local
SQLite discriminator, previous-behavior red result and limits are retained in
[`client-presend-small.md`](../evidence/storage-local-xfs/client-presend-small.md#nonempty-source-discriminator-and-one-call-local-improvement).
Measured on 16 MB of output (2026-11-18, fingerprint matcher): 10/60/600 known
values took 147/130/135 ms without a hit and 175-196 ms with one; the shortest
legal value (8 characters, `b` = 4) costs about 830 ms. For comparison, one
regex alternation took 145/1,243/19,672 ms and a per-key `str.replace` loop
20/118/1,049 ms.

The Python task scope carries the admitted owner and tenant even on server
runs without a request-routing carrier. Durable redaction reads and caches by
that full boundary, never by numeric owner alone. An owner-only call outside
that task scope still uses the default (empty) tenant. With a request-routing
carrier, redaction uses only the admitted repository for model-routing keys,
keeps fingerprints invocation-local, and consults neither the durable
repository nor its stamp. Unavailable credential sources refuse that scoped
execution rather than falling back to durable storage.

The durable set is rebuilt only when a change signal moves, never on a timer:
the vault store or `server_config.json` (inode, size, mtime), and for an owner
the per-owner stamp `data/config/model_routing_secrets.<owner>.stamp`. The
stamp invalidates all cached tenant boundaries for that owner on next use;
it is a change signal, not a cache key.
`ModelRoutingRepository` replaces that stamp atomically (new inode, body = owner
and storage revision, never a secret) after every aggregate commit, secret put
(an in-place rewrite changes a key without a commit) and secret delete, in
whichever server process wrote (`change_notifications.mark_model_routing_secrets_changed`;
the push wake hint reaches only its own process's sockets). A check is about
3 µs of `stat` per file per write. A failed vault/config reload keeps the
previous set until the file changes again; a failed model-routing read keeps
the previous set (or the owner-independent set when there is none) and is
retried on the next call, so a storage outage at the first write cannot leave
the owner's keys unknown until the next routing change. Only the exception type
is logged. Values are never logged.

Existing records are not rewritten and reads are not masked: records written
before this change keep whatever they held until the credential is rotated.

Problem: only injected vault values were redacted. A command that printed a key
it read from a file, or an MCP server echoing its configuration, put the live
value into stored tool outputs and transcripts, which were re-shown to models
and exported (2026-11-18: a provider AppId in a Worker's stored tool output).
Decision: exact known-value redaction at the two seams every result and record
passes. Alternatives rejected: entropy or pattern scanning (heuristic: misses
opaque values, redacts hashes, needs threshold knobs); one regex alternation or
a per-key loop (cost grows with the number of keys, 19.7 s for 600 keys on
16 MB); redacting at each tool (every new tool would have to remember it);
rewriting existing records (destroys evidence; rotation voids those values).
For model-routing keys, alternatives rejected: a module-global current user or
plaintext key cache (the owner's boundary forbids both); re-reading the
authority on every write (one storage read plus N decryptions per write);
the browser push hint as the signal (process-local); a periodic refresh (a
timer knob that still leaves a window).

Remaining gap, not changed now: native checkpoint-journal frames
(`native_checkpoint_control`) bypass `command()`. Tool results already enter
them redacted, because settlement redacts before the `role: tool` message is
appended, and the native gateway settles through the same pipeline. What can
still reach a frame raw is model- or user-authored text (a key typed into a
message or tool arguments) and `tool_recovery` metadata. Redacting there is
unsafe without a native-checkpoint change: journal state is bound by
`checkpoint_state_digest` across capture, `pending`, ACK and reconciliation
(`native_file_recovery`, `NativeCheckpointPolicy.reconcile`), and the
restored state must reproduce the paid prefix exactly; rewriting it in the
transport would make recovery refuse or diverge from what the provider was
billed for. Also not covered: live progress streamed before storage, and
model-routing header-only credentials (`extra_headers` values carry no key
label to tell a token from an ordinary header value).
Verification: `tests/credentials_vault/test_known_credential_redaction.py`,
`tests/credentials_vault/test_model_routing_credential_redaction.py`.

**Children Tofu starts never inherit the running server's storage handles.**
`inherited_child_environment()` in `lib/tools/process_environment.py` is the
one place a child's environment starts from the server's own. It withholds
`_SERVER_PRIVATE_STORAGE_ENV`: `TOFU_STORAGE_CONNECTION_FILE`,
`TOFU_STORAGE_TOKEN`, `TOFU_STORAGE_PARENT_PID`, `TOFU_STORAGE_SERVICE_ID`,
`TOFU_STORAGE_SERVICE_STATE` and `TOFU_STORAGE_RETAINED_ENGINE_SHA256` (the
retained storage host's engine pin, which a script's storage attachment would
admit instead of its own checkout's engine). It also withholds ambient
credentials: the names `_SENSITIVE_ENV_SUFFIX_RE` matches (`*_TOKEN`,
`*_API_KEY`, `*_PASSWORD`, …) and `_SENSITIVE_ENV_EXACT` (`SSH_AUTH_SOCK`,
`DATABASE_URL`, …). Every child Tofu starts builds on it:

- commands (`_get_cmd_env`) and workspace runtime preparation;
- the 大象 bridge launcher;
- stdio MCP servers and their installers;
- scheduled jobs and readiness predicates;
- Project Brain checkers;
- local model servers, renders, media helpers, paper builds and PDF validation;
- the desktop smoke server, the Codex login probe and Tofu's own Git.

Each caller adds what its child needs: vault-selected credentials, a configured
MCP server's `env` (vault references included), tool paths. Storage
configuration stays inherited: backend selection, `TOFUDB_BIN`, fastpath, RPC
budgets and `PORT` let `debug/inspect_conversation.py` follow the configured
backend to the application's loopback API or the read-only SQLite fastpath.

Problem: with the connection file inherited, any script importing `lib.storage`
selected the live engine as its attach target, and a SQL Sidecar started from a
child would publish its own document to the live path. Only `_get_cmd_env`,
workspace runtime preparation and the 大象 launcher filtered. Every other spawn
path copied `os.environ` or passed no environment, so an MCP server, a scheduled
job, a Project Brain checker or a skill sandbox could reach live storage, and a
scheduled command or checker received the ambient credentials a command is
denied.

Decision: one builder, enforced by `tests/meta/test_child_environment_builder.py`.
The guard fails when application code under `lib/` or `routes/` builds a child
environment from `os.environ` itself, or spawns Tofu-started work
(`work_process_argv`) without an environment. Its declared sites state why they
read `os.environ` directly:

- the storage authority child needs the storage host's service identity;
- the Desktop Agent runs on the user's own machine;
- the pinned Git snapshot helper runs as the query process itself;
- Git target resolution starts no process.

The handle set mirrors the instance transport keys the manager excludes from its
configuration identity (`_TRANSPORT_KEYS` in `serverctl_pkg/native_storage_host.py`),
and a spec fails when one is missing. Without the handles, a script's
`StorageSupervisor()` selects a managed child, which contends for the exclusive
project lease instead of attaching. Ambient credentials no longer reach MCP
servers, local model servers or Tofu's own Git either. A child that needs one
takes it from its configuration (an MCP server's `env`) or a vault selection.

Alternatives rejected:

- a filter at each spawn site: that is how these paths were missed;
- an allowlisted environment: it drops ordinary configuration children rely on
  (proxies, locale, toolchain and cache paths);
- removing the handles from the servers' own environment: they read them to
  attach (`lib/server/server_assembly.py`), and the storage authority child needs
  them (`lib/storage_authority_sql/native_launch.py`);
- per-script `env -u` unsets: they depend on every caller remembering them;
- dropping every `TOFU_STORAGE_*`/`TOFUDB_*` name: it breaks backend-following
  diagnostics and engine checks;
- the pytest scrub in `tests/conftest.py`: it covers only pytest.

Verification: `tests/tools/test_spawned_children_storage_environment.py` (a real
child through each Tofu-started path),
`test_command_child_drops_live_storage_handles_but_keeps_storage_configuration`
and `test_child_environment_withholds_every_storage_transport_key` in
`tests/tools/test_process_environment.py`, and the guard.

The command dispatcher passes the containing authorized root explicitly.
The nearest complete `.venv` from cwd up to that root wins; a leading literal
`cd` inside the root starts that search where the command's work runs. On POSIX, an incomplete marked environment keeps shell,
Git and non-Python tools usable; Python/pip PATH launchers fail visibly with
exit 127 instead of selecting the server interpreter. Windows retains the
launch-time refusal. A server activation marker or an ancestor outside the
root cannot select Python. Restricted environment symlinks are checked before
availability handling and remain refused.

Problem: eager dependency preparation turned missing Python into failure of all commands, preventing diagnosis and repair. Decision: an unavailable source venv is represented in the private task tree without changing the source; fail-closed Python launchers live in reconstructible tool cache and disappear from selection after the task venv is repaired. An existing task environment wins over a broken source. Bridge creation errors roll back only the newly created task venv under the workspace lease, so retries do not accept partial bridges. Alternatives: silently selecting server Python breaks isolation; refusing every shell command prevents recovery; reinstalling source packages mutates shared state and hides the original fault. Recovery verification: `tests/project_mod/test_workspace_python_recovery.py`. Incomplete-venv environment assembly (100 warm local calls): median 3.73 ms, p95 4.40 ms; ten cached launchers, zero child processes or per-call files. Healthy environment selection does not scan PATH or allocate these launchers. CLI directories include uv's configured bin, `~/.local/bin`, Cargo's bin and an explicit npm prefix. Installer-created bins work in the same command and later calls. Commands and MCP reuse the existing `TOFU_MCP_CACHE_DIR` root (default `data/mcp-cache`); explicit package-manager settings win. That root's `XDG_CACHE_HOME` never moves Playwright's browser registry: the child keeps the registry its environment resolved before the redirect ([tools domain map](../modules/tools_execution.md), "Children launch browsers from the installed Playwright registry"). Only MCP launchers add the supply cutoff and pin uv to the server's Python minor ([tools domain map](../modules/tools_execution.md), "MCP launcher interpreter pin"); command children keep uv's own interpreter selection. Restricted commands use workspace-local install/cache paths. Installed tool environments are user-controlled durable artifacts, never cleared as reconnect cleanup.

Use `command -v TOOL` before reinstalling. For Python project dependencies,
create `.venv` once at the root; use `uv tool install PACKAGE` for persistent,
isolated CLI environments. Ordinary pipelines retain native shell semantics.
`export` lasts for one invocation; configuration and persistent installations
are the cross-call mechanism. The read-only diagnostic is
`python3 scripts/check_tool_environment.py --cwd PROJECT --project-root PROJECT
--launcher TOOL`; add `--kind mcp --mcp-config SERVER_JSON` for one configured
MCP server. Reports contain only path selection and executable resolution.

Problem: installation, environment selection and readiness disagreed, causing
false missing-tool reports and repeated installs. Decision: one validated child
mapping with explicit precedence and persistent discovery. Alternatives:
sourcing shell rc files introduces arbitrary startup side effects; reinstalling
on lookup failure hides PATH errors; disabling pip isolation risks the runtime.
Focused verification: `tests/tools/test_process_environment.py` plus command and MCP suites.

Environment assembly measurement (100 warm local calls): median 0.36 ms,
p95 0.40 ms, zero new files or processes without an installer. Persistent
package/tool directories are created by package managers, reused across calls,
and retained with their configured root. No extra worker, timer, automatic
installer or reconnect-time tool deletion is introduced. MCP sets
NODE_USE_ENV_PROXY, retaining explicit options without injecting unsupported
NODE_OPTIONS flags into old Node runtimes.

**Agent and MCP children resolve the launching instance's data root (2026-11-18).**
Problem: a command or stdio MCP child receives the tool cache's `XDG_DATA_HOME`
(`<data>/mcp-cache/share`) and a Worker command starts in a task worktree that
has no `data/`. Tofu code run there (`policy_path(owner)`, `data_root()`,
`integration_control._control_root()`) resolved the per-user base
`<data>/mcp-cache/share/Tofu`, so it read another router home and silently fell
back to the built-in Hope queue policy instead of the owner's
`<data>/router/<owner>/HOPE_QUEUE_POLICY.json`. The live guards were not
affected: hosts compute `TOFU_HOPE_QUEUE_POLICY` and bake it into the `hope`/`mlp`
launchers from their own base. Decision: `_get_cmd_env` and
`build_stdio_environment` call `process_environment.bind_runtime_base`, which
sets `TOFU_DATA_DIR` to the launching process's `<runtime base>/data` unless the
mapping (an operator's MCP `env`) already names one. Landing verification keeps
its allowlisted environment and `tests/conftest.py` pins its own data root.
Alternatives rejected: dropping the `XDG_DATA_HOME` redirect (it is what lets
`uv` run on a read-only home); deriving a worktree's base from its Git common
directory (it misses non-worktree children and adds Git parsing to the stdlib
path policy); a caller-side fallback in the policy readers. Verification:
`tests/tools/test_hope_queue_policy.py::test_tofu_child_in_a_dataless_worktree_reads_the_launchers_router_policy`.

**Project toolchains are declared, not sourced.** `_get_cmd_env` applies the
project's `tofu.toolchains.json` after `apply_tool_paths` and after a managed
task checkout's cache defaults: installed toolchains' directories join the
child's PATH (prepended, or appended for prefixes that must not shadow system
programs) and its declared variables, for every command of that project and
every Worker checkout. Locations must be on persistent storage (`/tmp` is
refused), a missing install is skipped and named in `TOFU_TOOLCHAINS_MISSING`
with a notice on exit 127, and a malformed registry refuses the command with
the fix. No package is installed at environment-build time. A declaration wins
over the task's default `UV_CACHE_DIR`/`PIP_CACHE_DIR`/cache root, so a
project that explicitly needs a persistent package or tool cache keeps it.
Owner and contract: `lib/project_mod/toolchains.py`,
[PROJECT_TOOLCHAINS.md](../PROJECT_TOOLCHAINS.md); task cache policy:
[RESOURCE_CONTROL.md](../RESOURCE_CONTROL.md), "Worker command scratch and
package caches".

A task checkout's scratch survives a parent Stop or settlement while any
`run_command(background=true)` child of that task is still running: delivery
and discard hold on `background_commands.task_has_running_commands`, and the
next pass after the last child exits reclaims the checkout and scratch. The
parent's exit is not proof that the child stopped, and sibling commands share
the task scratch. Verify
`tests/storage/test_task_command_background_lifecycle.py`.

## Write and project boundaries

Large or binary outputs follow the producing tool's recovery policy; they are
never dumped wholesale into the next model request or logs.

`edit_file` only replaces (see "Replace-only `edit_file`" in
[`../modules/tools_execution.md`](../modules/tools_execution.md)). An anchor must
match once unless `replace_all` is set; `replace_all` replaces every match.
The supplied replacement text is applied even when it retains the anchor at
either boundary, inside the text, or as a deliberate duplicate. Redundant
argument characters are not a write error: no style-only retry or new line
breaks are introduced. Root authority, read/freshness checks, unique matching
and atomic writes remain mandatory. Exact replacement matches preserve existing
CRLF and missing-final-newline bytes.

Python syntax feedback from a unified edit batch compares each file's original
text with its final successfully written text, once per file. Intermediate
in-memory syntax errors that later edits repair do not trigger follow-up work.
Warnings remain advisory and bounded to the existing Python parser budget;
already-invalid files are not newly blamed, and failed writes produce no
success warning. Desktop edits retain their sequential per-edit commits and
use the final committed state for the same batch-level feedback.

Restricted agent/API absolute reads and writes use the same conversation/task
root registry as project-relative dispatch, including `execute_tools` children.
The trusted dispatch identity binds that registry only for the call lifetime;
a missing scoped registry denies access instead of borrowing global roots.
Targets are checked after symlink resolution, so an in-project symlink cannot
grant access outside the registered roots. A tool's requested cwd/path is not
root-registration authority; the runtime must register its project first.

Absolute-path writes outside every registered workspace root never expand the
workspace. All model-facing write tools refuse them with
`OutsideWorkspaceError` before registry mutation; the refusal names the folder
the user can add to the workspace. Temp scratch registers nothing; forbidden
system paths remain refused. UI drops remain stricter and require adding the
folder first.

An isolated task's shell writes are admission text, not a filesystem sandbox.
`command_workspace_refusal` refuses a literal target that resolves to a
canonical or peer checkout after literal `cd`/`pushd` and after substituting
the plain literal values the command itself binds (`D=/path; touch "$D/x"`);
Git is resolved by `git_command_scopes`, which refuses a directory only the
shell can choose at run time. Every command still runs with the server user's
full filesystem access: a target computed at run time (command substitution,
`read`, an unbound or caller-exported variable), a directory a program enters
itself (`env -C` for non-Git commands), and a program that writes by itself
(Python, a script, a build tool) are not seen. The write/edit tool checks
above resolve real paths; arbitrary processes are not under that check. A true
write boundary requires an OS mechanism (read-only bind mount or Landlock over
canonical/peer checkouts, or a separate runner UID with ACLs), which this
policy does not provide.

Same-repo worktree (2026-10-04): a write into a git worktree whose main repo
IS a registered root (or whose repo shares its common dir with one) is a
bounded expansion of the current project, not a silent workspace mutation: the
checkout root registers conv-scoped (root-added signal) and the write
proceeds. This is the only way a write extends the workspace; a non-git
directory or an unrelated repository is refused.

No confirmation flag (owner decision 2026-11-12). *Problem:* the write tools
offered `allow_outside_workspace=true` "after the user confirms" the
destination, but no product surface asks for or records such a confirmation,
so the flag was only the model's own assertion: on 2026-11-06 delegated
Workers set it on their own and registered new roots (`tofu_2`,
`interview-materials`). Its descriptions also left out
the worktree rule, which steered a session into editing a lane through shell
scripts. *Decision:* the parameter and every mention of it are gone from the
write schemas, executors and refusals. A stale flag grants nothing: no
executor reads it, and the strict `write_file`/`edit_file` contracts reject it
as an unknown argument (the `edit_file` reshape drops it first).
*Alternatives rejected:* a confirmation dialog (a new approval flow for what
adding the folder to the workspace already does); writing outside silently
(the 2026-08-31 rule against invisible workspace expansion stands).

Project identity survives directory renames. `GET /api/v1/project/recent`
reports disk liveness. `POST /api/v1/project/recent/relink` validates the new
path and rekeys owner aggregates in one `project.relink` storage command. It
merges recent counts, migrates active and recoverable conversation project
pins, and atomically rekeys the signal-driven Project Brain projection plus
its retained event tail.
`POST /api/v1/project/git-root-hint`
finds the nearest enclosing `.git`
directory or gitfile for subdirectory staging.

## Bounded result envelopes

`tools.resultEnvelope` ships as `v2`. `ToolResultEnvelopeV2` is the internal
budget/evidence record: stable status, summary, at most 64 structured items,
cursor, truncation, byte counts, freshness/evidence ID, and typed recovery. It
is not copied wholesale into provider tool messages.

Problem: a normally returned error could lose its execution verdict when
serialized, leaving a successful card/cache/audit despite failed canonical
evidence. Decision: host-generated typed errors carry failure metadata through
both serializers; the shared executor and settlement consume that metadata.
MCP's protocol error flag takes precedence over prose prefixes. Successful
responses containing error examples remain data. A failed batch child or an
incomplete source/view does not fail a successfully completed outer operation.
Alternatives rejected: parsing arbitrary result JSON or matching message text
would misclassify documents; changing only a display adapter would leave direct
consumers and canonical receipts inconsistent.
Redaction preserves a producer envelope only while its complete source remains
that same valid envelope with the same status. Independent raw sources never
inherit a view's envelope authority. Typed error code, retryability and recovery
advice survive budgeting without repeating the error inside generic items.
Verify `tests/tasks_pkg/test_tool_outcome_finality.py` and
`tests/tools/test_canonical_tool_result_pipeline.py`.

Settlement splits the record once. Complete text remains text; complete structured success uses its compact JSON value; partial/error results retain only actionable non-empty fields. Constant recovery plumbing (`observation: "new"`, `historicalRecovery: false`, the single-valued `kind: "source"`) stays server-side and is re-inflated from class defaults when the sparse projection is read back; so are source-recovery arguments that would merely restate the still-adjacent tool call — only genuinely narrowed replay queries (`read_files` slices) project `recovery.arguments`, and the constant `cursor: "0"` never projects at all. The bounded `v1` sidecar carries evidence outside provider messages. Artifact-policy tools expose at most 8,000 tokens and store recoverable overflow in the owner-scoped content-addressed repository. Source-policy tools may use the otherwise-idle 24,000-token round allowance and never copy overflow into that repository; the aggregate sibling ceiling stays 24,000 tokens.

`search_files` source recovery states exactly what was withheld. A capped or
char-limited result ends with a bounded two-line trailer naming the fired
limit and the per-file remainder distribution (counts and line ranges from a
short post-cap drain; index-path skipped chunks get an exact bounded count
pass; hitting the counting ceilings marks the total as a `+` lower bound).
Recovery is `path`/`include` narrowing when the remainder spreads across
files and the `from_line` per-file line floor for paging one file — a
line-number cursor like the `read_files` range, never a match ordinal. A
drain that reaches the backend's natural EOF proves the page complete, so an
exactly cap-sized result is not marked truncated. Path-printing searches run
with `--null`, so a path always ends at a NUL byte, and single-file searches
print bare `lineno:` records. Line numbers, the `from_line` floor, match
counts and per-file grouping therefore never depend on a `:` or `-N-` run
inside a path or the content (log timestamps, dated file names).

`read_files` source recovery preserves requested identities, shares preview
space fairly, retains at most 20 public reads, and narrows replay to a shared
600-line window.
 Reversed line bounds are swapped before narrowing, mirroring
the read handler's repair, so replay stays inside the range that was actually
read.
 `none` recovery produces a bounded preview with no
recoverability claim. The 8,000-token decision uses final model projection and
exact visible bytes. Shortened success is `partial`, never `ok` plus truncation;
producer-side omissions remain authoritative.

Recovery tools stay eagerly callable whenever an artifact reference can be
emitted. Internal envelopes live only through the current aggregate-budget
pass or bounded dedup receipt. Reconstructible overflow expires after 24 hours
by default, with a seven-day hard ceiling and bounded reclamation. Storage
failure returns an honest preview and narrower-rerun hint without an unusable
artifact reference. Paper adapters default to V2; the explicit legacy arm is
fingerprint-isolated from live tasks.

Explicit `read_files` line bounds remain authoritative for project, absolute,
and uploaded text paths; small files are never widened. Bounds are positive,
1-based and inclusive: an omitted start means line 1, and an omitted end means
EOF. A reversed pair is corrected and announced; an empty or out-of-bounds
range is an error. Each batch occurrence executes and has its own ordered result
and producer receipt, including repeated paths, overlaps and failures. A
missing receipt is `unknown`, not an `ok` inferred from another occurrence of
the same path. These rules apply before the existing bounded model view and
source-recovery policies; a shortened view remains explicitly partial.

## Timeouts and loop guards

Timeout attribution is exact. The ordinary pool ceiling (`TOOL_PARALLEL_TIMEOUT`,
default 300 s) bounds each parallel occurrence from submission. Its collection
deadline is the larger of that ceiling and the tool's declared timeout.
Problem: a 300 s batch deadline cut off `await_project_workers` before its
normal 1800 s wait result; its subsequent 1805 s timeout still expired during
result collection. Decision: collect with independent deadlines and derive a
bounded wait's execution deadline from the wait argument's JSON-schema
maximum plus `TOOL_WAIT_COMPLETION_ALLOWANCE_MS` (60 s), the liveness budget
for result collection and handler unwinding, instead of maintaining separate
per-tool timeout constants. The schema declares defaults too: omitted
`poll.wait_s` remains an instant snapshot. Per-call values select their own
derived bound. The same rule covers command, task, swarm and Worker waits through
`poll` and the compatibility `await_agents`, `await_project_workers` (1800 s by
default) and `check_background_command` surfaces. A
registration wait is not synchronous (`await_device`), and an approval-policy
TTL is not a wait (`set_approval_delegate`); neither gains this allowance.

Problem: an MCP server's bounded wait was invisible to both deadlines.
`mcp__hope__watch_job` waits `timeout_sec` (default 300 s), a name the
derivation did not read, so its collection deadline was the 300 s ceiling and
its MCP transport budget a hand-synced per-server `timeout` (360 s). Every
unfinished watch was cut at 300 s, and three in a row tripped the
consecutive-timeout breaker (ndp, 2026-11-12). Decision: `timeout_sec` is a
bounded-wait name too, and its declared maximum sets the call's collection
deadline and, through the same function, extends a finite transport budget in
`MCPBridge.call_tool`. The server's schema is the one source: hope declares
`maximum: WATCH_MAX_WAIT_SEC` and returns a successful `still_running` result
within it, so a still-running watch is never a timed-out round. An external
(MCP or custom) tool's declaration only extends: it arms no cancelling timer
(`tool_declared_by_registry`), because it may bound only part of the call
(hope's `experiment_login` waits its shared approval outside `timeout_sec`),
and a malformed external bound declares nothing. Alternatives rejected:
raising the 300 s ceiling for MCP tools, which bounds nothing; hope reading
Tofu's deadline from a new environment value, a second knob; trusting any
external maximum as a whole-call bound, which would cut those login flows
from 300 s to 170 s. Specs: `tests/tasks_pkg/test_tool_parallel_deadlines.py`,
`tests/tools/test_tool_declared_timeout.py`,
`tests/mcp_protocol/test_mcp_call_health.py`.
An expired occurrence requests its own runtime cancellation immediately and
closes result publication; longer siblings continue and retained receipts
stay unchanged. The collector sets that per-call cancellation and runs the
call's registered resource callbacks on their own thread (on the collector only
if the host refuses the thread), so a noncooperative callback cannot hold
sibling collection or the round's return
(`tests/tools/test_tool_pool_cancellation.py`). Worker waits and poll waits
observe the same per-call cancellation through their existing interruption
loops and unsubscribe their notifications. This abandons only the wait: no Worker, swarm agent or
background command is restarted or cancelled by its timeout.
Alternatives rejected: reducing the advertised wait would break the one-long-
wait contract; another fixed per-tool deadline can again drift from its schema;
one enlarged batch deadline prolongs unrelated hung tools; a human-wait
exemption removes finite timeout and reaper safeguards. Verification:
`tests/tasks_pkg/test_tool_parallel_deadlines.py`,
`tests/tools/test_tool_declared_timeout.py` and the Coordinator worker suites.
`poll`'s reaper-safe wait of up to 1500 s remains below the stuck-task silence
threshold (`reaper_safe_wait_s`, normally 300 s of margin), and returns on
completion, waiting input or its cap ([cost decision](../LLM_COST_OPTIMIZATION.md#long-waits-and-the-conversation-tail-ttl)).

**Command batches.** Problem: a multi-command `poll` waited serially, so a
running command could hide a completed sibling until the entire wait cap
expired. Decision: observe all command handles before waiting and between the
existing interruptible wait slices. `mode=any` (the default) returns when any
command completes; `mode=all` waits for all, under one shared deadline. Each
observation retains user/task ownership checks, and missing handles are
reported as unavailable rather than replaced by stale snapshots. Cancellation
and pending input end the wait without stopping commands. Alternatives
rejected: shortening the cap increases model calls while useful work runs;
waiting serially preserves the ordering defect. The controlled-clock regression
in `tests/tasks_pkg/test_poll_command_batch.py` changes a completed sibling's
delay from the requested 1500 s to 0 s, and observes a sibling finishing during
the wait within the existing one-second slice. These are wait semantics, not
a claim that the underlying command itself runs faster.

`ToolSpec.timeout_ms_by_name` declares a tool's own deadline: on expiry the
call's runtime context is asked to cancel cooperatively, and only that timer's
own firing replaces the late result with the canonical
`Tool execution timed out: <name>` sentinel, an `error` receipt status, and a
`_declaredTimeoutMs` attribution marker. An outer user abort or the pool
ceiling never produces the declared-timeout marker, and ratified human-wait
exemptions (`_SERIAL_BLOCKING_TOOLS`) never arm one. Declarations are
validated at registration (names ⊆ `provides`; integer within
[1 s, 3600 s]) — a bad declaration fails loud at load, not mid-task.

Loop guards correct before they stop, and never in the same round: a round
in which any guard issued a correction never also stops, so the model always
answers the newest correction. A human steer resets the exact-repetition
chain because it measured an unattended loop the operator has already
redirected (`reset_tool_loop_guard`, called at the steer-drain boundary).
The same reset retires redundant-read and unresolved-artifact warnings,
because the new instruction can require re-reading; a later stop first needs
a fresh correction. Visible read evidence, stagnation streaks and the
explicit-noop history survive the steer. The remind-only rung
(`tool_repeat_reminder`) fires once per repeat digest one step below the
corrective nudge: it never vetoes, advances
no escalation counter, and audits on its own `_toolLoopReminders` ledger so
it cannot consume the one-correction-per-turn slot the nudge/stop escalation
and stagnation detectors read.


### Conditional Git guard rejection metadata

The Git guard's pre-execution refusal stamps `rejection.kind = git_guard`,
`condition = competing_workspace_writers_settled_or_acknowledged`, and
`retryPolicy = {mode: after_condition_change, automatic: false}`. The existing
`retryable: true` means the operation can be reconsidered after its condition
changes, not that any automatic continuation may immediately replay it. This
metadata grants no execution authority and changes neither acknowledgement
receipts nor execution leases. Finalization preserves the descriptor in the
failed Turn error; stall recovery and swarm continuation consume this evidence
as specified in `TURN_SETTLEMENT.md` rather than interpreting refusal prose.


Decision: command progress timing uses the task execution clock: the spawn callback maps the effective timeout budget into that clock's epoch anchor; progress captures `execTimingAtMs`, `execElapsedMs` and optional `deadlineRemainingMs` before observation. These are samples, not a continuously updated stopwatch. The UI formats the latest backend sample and never advances it with its own clock. Missing samples keep ordinary running status without fabricated time. This reuses existing progress frames/coalescing and adds no polling request, thread or queue; existing event byte budgets include the extra numeric fields. Problem: browser/wall-clock jumps changed command countdown and elapsed time. Alternative rejected: correcting a client stopwatch still estimates unobserved execution and creates a second timing authority. Backend sampling keeps the actual spawn boundary, effective timeout and observer delay distinguishable. Local measurement (`benchmarks/execution_clock.py`, Python 3.12.13, 100,000 samples × five): sampling/update median 921.4 ns; all three compact numeric fields add 79 bytes to a compact progress-event JSON envelope. This is producer overhead, not a bound on model/subprocess time. The command's 1 Hz browser ticker and DOM scan are removed; watcher scheduling countdowns retain their existing owner.

## Errors that need the user

Problem (2026-11-13): one Worker Turn called `mcp__xuecheng__create_doc` 133
times with changing titles, interleaved with other work, 88 of them in one
round. 121 calls returned the shared SSO adapter's typed `SSO_LOGIN_NOT_APPROVED`
error (`user_action_required: true`), and each re-sent a 大象 login approval to
the owner. The adapter now keeps at most one approval outstanding, but nothing
stopped the Turn: the loop guards above catch identical repeats in consecutive
rounds, redundant reads and one failing shell command, and these calls had
different arguments, ran between other tools and were not shell commands.

Decision: the task engine honors the error's own contract.

- `lib/tools/user_action.py` is the only reader of the declaration. It reads a
  failed MCP result's `structuredContent`: `user_action_required: true`, or a
  `model_action` that asks the user (`ask_user_then_request_login`,
  `ask_user_to_approve_then_retry`). These come from the adapter's vocabulary
  (`packages/tofu-mtsso-auth`, "错误形状"), and a parity spec keeps the two in
  step. Text, error codes and successful results never declare one; a status
  probe that reports `login_required` succeeds.
- The requirement covers every call that needs the same authority: all tools of
  that MCP server, called directly or through `call_mcp_read_tool` /
  `call_mcp_write_tool`, because they share its session and identity. A
  built-in tool's requirement covers that tool.
- `lib/tasks_pkg/user_action_guard.py` applies it for the rest of the Turn.
  Settlement records the first requirement per scope. The model receives that
  first error unchanged, so a model that asks the user ends its Turn normally.
- Worker-side admission keeps every later call in the scope from its tool,
  before approval or hooks run. The call settles `rejected` with the typed,
  non-retryable `awaiting_user_action` result, whose `items[0].userAction`
  names the requirement.
- At the end of a round that held a call back, the root loop stops the Turn as
  the user-action guard. `_abort_reason` is `awaiting_user_action`, a Tofu guard
  in `lib/turn_verdict.ABORT_CAUSES`: the Turn settles `failed/generation_error`
  and never reads as a person's Stop (`TURN_SETTLEMENT.md`, "Abort causes").
- The need surfaces once, as the Turn's error: kind `tool_call_rejected`, not
  retryable, with detail and hint naming the tool, the error code and the
  required action, and a `userAction` extension `{scope, tool, errorCode,
  requiredAction, modelAction, message}`. A person sees it on the Turn. A
  Coordinator's `poll` of the Worker returns it as `error.userAction`
  (`lib/conversations/coordinator_workers._settled_failure`).
- New user input lifts the requirement. A new Turn starts without it, because
  it is runtime state of the live Turn and never persisted; a person's steer
  clears it at the steer-drain boundary.

Limits: calls emitted in the same response as the first failing call start
together with it and cannot be recalled; the adapter's single outstanding
approval keeps them to one prompt. A resumed attempt learns the requirement
again from its first such result. The native gateway shares the admission gate
but not the root loop's end-of-round stop.

Alternatives rejected:

- A count, time window or similarity threshold on failing calls (AGENTS.md
  principle 5). The incident would still spend that many calls and approvals,
  and any value either stops legitimate retries or lets the loop through.
- Relying on the error text or on prompt guidance. The model saw the adapter's
  `model_action` on every one of the 121 errors and kept calling.
- Ending the Turn at the first such error. A model that reports the need or
  finishes independent work is not looping; only a further call shows that it
  ignores the contract.
- Scoping the requirement to the exact tool name. Every 学城 tool shares one
  session, so a looping model could still spend a failing call on each tool.
- Lifting the requirement on a later success in the scope. A status probe
  succeeds while the login is still required, and no call in the scope is sent
  after the requirement anyway.
- Matching codes such as `SSO_LOGIN_NOT_APPROVED` in the engine. That is a
  second vocabulary that drifts from the producer's contract.

Verification: `tests/tasks_pkg/test_user_action_guard.py` runs the incident
shape through the real root loop, dispatch pipeline, MCP handler and bridge.
It also covers per-document, configuration and retryable errors, retries,
another server, the progressive wrapper and a steer. Further specs:
`tests/tools/test_user_action_contract.py` (declaration, scope, adapter
parity), `tests/turn_lifecycle/test_abort_cause_table.py` and
`tests/project_mod/test_coordinator_workers.py::test_poll_hands_the_coordinator_a_worker_awaiting_user_action_as_a_typed_result`.

## Repeated rejected calls: tool design or model fallback

Problem (2026-11-26, owner request): a model that re-sends a call its tool
refused keeps spending requests on a decision that cannot change. The guards
above cover invented tool names, user-action scopes and identical *whole
rounds*; none covers the interleaved shape — a real tool, the same arguments,
the same refusal, with other work between the attempts. Nothing recorded that
the same refusal had already happened, so no periodic review could tell a
contract defect from a model ignoring a correction it was already given.

Decision — detection belongs at the dispatch seam, adjudication at the
existing periodic evidence owner:

- **Dispatch seam (implemented).** `lib/tool_input_repair` already owns every
  pre-execution refusal and the model-facing text it returns; it is the only
  layer that sees the `(tool, refusal code, arguments)` triple at the moment
  of refusal. `record_contract_rejection` counts that triple per
  conversation (spanning follow-up tasks), and the second occurrence appends
  one constant sentence naming the repeat to the same refusal
  (`build_repeat_notice`). The first repetition of a pattern emits one
  `tool_rejection_repeated` audit event carrying the tool, code, argument
  digest and a `diagnosis`: `model_ignored_correction` when the contract
  named a correction the model ignored, `contract_gap` when it named none
  (there was nothing the model could have done differently).
- **Periodic adjudication (not implemented; consumer exists).**
  `lib/optimizer/analyzer/_audit.py` already clusters `tool_error` audit
  events by fingerprint into `recurring_issues`, and the Daily Optimizer is
  the existing periodic reviewer. Extending that projection with
  `tool_rejection_repeated` is the natural home for “is the tool’s design
  wrong?”. It is deliberately not wired yet: its prompt/action whitelist is
  budgeted, its proposals are suggest-only for tools, and the event stream
  must first show which patterns actually recur before changing what the
  optimizer reads.
- **Fault patrol is not the executor.** The Router Watchdog monitors
  infrastructure faults at Turn granularity (`docs/ROUTER.md` R7): failed
  Turns, dispatch recovery, outbox/channel health, storage fences, quota
  lanes. It never executes or delegates work, so it can neither see a tool
  refusal nor change a model-visible result. It remains the escalation path
  for an operator-visible defect, not the repair path.
- **The tool layer cannot own this.** A handler sees one call and owns one
  capability; letting it observe a conversation, or rewrite the caller’s
  request, would create a second behavior authority behind a stateless
  boundary.

Detection is structural, not thresholded. The identity is exactly
`(conversation, tool, refusal code, canonical argument digest)`. A call is a
repetition when that identity has already been refused: the second occurrence
is the definition of “repeated”, not a tunable cut-off. It is distinguished
from legitimate activity by construction:

- only **pre-execution refusals** are counted — nothing ran and nothing
  changed, so the identity cannot succeed on resend;
- a **corrected retry** changes the arguments (hence the digest) or the code,
  and is never counted as the same identity;
- **successful idempotent replays** (`poll`, unchanged `read_files`, effect
  receipts) are results, not refusals, and never enter this count;
- **interleaving does not hide it** because the count is per identity, not per
  consecutive round. The whole-round digest in
  `lib/tasks_pkg/orchestrator/_tool_loop_breaker.py` still owns the stricter
  “identical rounds” case, and the model-visible repeat sentence is constant
  so that digest keeps matching after the first repeat.

Two dispositions, with different owners and different authority:

- **Fix the design** when the refusal names no correction (`contract_gap`), or
  when the same `(tool, code, path)` recurs across independent conversations
  and models. The fix belongs to the tool’s owning module (schema, handler
  validation, description, or `schema_hint`) and is made by an engineer/agent
  in a normal change — never by the running process and never mid-task. The
  audit event is the evidence that justifies it.
- **Give the model a fallback** when the contract already names the
  correction and the model resends anyway. The fallback is the existing
  refusal plus one sentence naming the repeat and the correction; it changes
  no status, retryability or result value.

Explicitly forbidden, by construction of the implementation: no automatic
replay of a refused call (and therefore none of a side-effecting operation);
no change to `retryable`, approval, or user-action gates; no suppression of
the typed code, path, message or `nextAction`; no new setting, environment
value, tuning constant or time window.

Alternatives rejected:

- A count/window/similarity threshold before acting (AGENTS.md principle 5).
  The repetition identity already is the evidence; a window would only decide
  how long to keep spending failing calls.
- Warning the model in a user-lane injection instead of in the refusal. The
  refusal is the only message that arrives attached to the call the model is
  about to resend; a separate reminder competes with the result it explains.
- Having the Watchdog inspect tool calls. It has no per-call stream and no
  execution authority; adding one would make a monitor a second dispatcher.
- Auto-retrying the refused call with repaired arguments. Repair already runs
  before validation; a refusal that survives repair is a semantic decision
  the harness must not guess.

Verification (implemented part): `tests/tools/test_tool_rejection_repeat.py`
covers the named repeat, byte-stable text across occurrences, different
arguments and reordered keys, the single diagnosis event and its two
`diagnosis` values, and a successful call that carries nothing. Neighboring
suites: `tests/tools/test_tool_input_repair.py`, `tests/tool_input_repair/`,
`tests/tools/test_tool_hallucination.py`,
`tests/tools/test_tool_loop_breaker.py`. The periodic adjudication has no
verification because it is not implemented; it would need optimizer evidence
and its own spec.

## Unified result surfaces and format policy

**Problem:** canonical capture, model delivery and frontend metadata existed, but debugging required separate source searches. Reports were often JSON strings containing escaped newlines; a field mismatch in async completion cards could hide the report while the model received it. **Decision:** `contracts/tool_result_surfaces_v1.json` owns result source precedence, model/frontend format policy, notification report tags, and bounded audit limits. `scripts/gen_tool_result_surfaces.py` derives the Python and TypeScript policy; `npm run check:tool-result-surfaces` gates drift. Unknown built-in, custom and MCP tools retain their producer output by default. `lib/tools/result_surfaces.py` exposes `inspect_tool_round`, `inspect_swarm_notification`, and `inspect_result_document` over existing Turn projections. No parallel result log, result table, transport, or replay owner is introduced. Frontend source resolution uses the same generated contract and honors explicit empty/null results; secondary `results` metadata never becomes proof of model delivery. The observer reports renderer inputs, not mounted HTML or proof of provider consumption. Repeated call IDs retain their Turn indices; unread history, missing evidence, deferred previews and diagnostic truncation remain explicit. Artifact reads use existing owner-scoped continuation APIs.

`get_agent_result` and only recognized agent-report portions of `poll` use an
opt-in text view before ordinary budgeting. All identities, outer and agent
statuses, errors, partial output and extra fields survive. Unsupported shapes,
opaque command/task output and typed errors remain unchanged. Authorized
formatted reports retain their original canonical JSON in the existing bounded
artifact repository; references remain in the evidence sidecar, without adding
plumbing to a complete model response. A storage-free/ownerless host retains
runtime canonical values without claiming durable retention. Programmatic
`tools.invoke` and result reuse consume original canonical values, not text
views. Frontend report cards render safe Markdown; JSON errors keep the generic
verbatim viewer. XML completion reports share their current/historical tags
with the same authority.

**Report evidence fidelity.** Problem: a separate ordinary JSON parse rounded
report metadata, converted finite exponent tokens to infinity or zero, and
silently selected one value from duplicate keys. The poll line formatter could
also rewrite a nested report inside an otherwise opaque error/array document.
Decision: report projection shares the numeric-token-preserving JSON parser and
serializer used by native artifact/gateway views. Only actual JSON strings
qualify as report text; numeric fields and unknown nested values preserve their
validated tokens. Duplicate keys, nonfinite constants and unsupported/deep shapes
retain the original source. Whole JSON objects/arrays that do not qualify are
never scanned as independent poll sections; native poll headers still delimit
one-line report receipts. Canonical retention and output-budget authority stay
unchanged. Alternatives rejected: float/Decimal normalization changes evidence;
dropping ambiguous fields hides source defects; formatting arbitrary nested lines
can erase error structure. Verify `tests/tools/test_agent_report_fidelity.py`,
including canonical retention and the sealed OpenAI, Anthropic and Responses
request bodies. These are offline request-shape checks, not provider execution.

A 2026-10-21 Python 3.12.13 local comparison kept ordinary report views
byte-identical. Seven alternating 200-call samples measured single-report
projection at 14.74 / 20.67 microseconds and a 16-report batch at 208.71 / 278.44
microseconds (before / after). Peak traced temporary allocation for the batch
was 219,289 / 223,497 bytes. This is the measured cost of preserving numeric
tokens, not a request latency, RSS or billed-token claim. Projection adds no
cache, retained history, thread or durable record owner.

**Alternatives rejected:** returning every internal field wastes context;
flattening every JSON result can destroy cursors, shapes and machine-readable
semantics; persisting another debug copy creates a second lifecycle and source
of truth. Audit findings are advisory: many or empty JSON fields require review,
not automatic deletion. Reports embedded in JSON and leaked internal envelopes
are independently identified. The inspector runs only on demand, scans bounded
JSON and caps records and previews. No model call, timer or background worker is
added. Tests: `tests/tools/test_result_surfaces.py`,
`tests/diagnostics/test_inspect_conversation_api.py`, and
`tests/visual/test_visual_tool_result_surfaces.py`.

### Local MCP file paths

`contracts/mcp_local_paths_v1.schema.json` owns the opt-in `tofu/local-paths` metadata
and maintained exact adapters for xuecheng `prepare_doc_edit.out_path` and `update_doc.from_file`.
Only connected stdio servers share host workspace paths; network servers and desktop files cannot claim this mapping.
Unrelated parameters remain opaque: names such as `path` or `out_path` alone confer no policy.
Declared files use admitted stable roots and canonical-to-execution mappings; all targets are checked before side effects.
Unknown roots, traversal outside roots, escaping symlinks, readonly outputs and canonical/peer writes refuse invocation.
Refusals name the effective target: an outside target lists the admitted roots (read-only marked) and the relative or rootname:path forms; an escaping symlink reports where it resolves.
Inputs must exist. Declared output parents are prepared only within authorized roots; no workspace lease is taken or awaited.
Transport cancellation is forwarded and ambiguous calls are not automatically replayed; a call cancelled before invocation is refused.
Receipts retain error, structured and media payloads and report effective absolute paths; transport failures never claim not-started.
Path routing grants no remote publication approval or new root, and does not sandbox the external server process.
External file writes retain their server durability/undo contract; directory preparation is not native file-history publication.
Problem: relative native writes and absolute MCP outputs could select different repositories.
Decision: deterministic primary/rootname paths and declared local-file admission shared by direct/progressive calls.
Alternatives rejected: guessing path fields or following file existence changes tool intent and server semantics.

## Search observation quality

**Search observation decision:** Problem—wrong-topic snippets, circuit-open engines and missing article tables could look like successful research. Decision—`tofu-search` 0.11 separates fetch admission/ranking from observation quality, enforces explicit site scopes before any fetch, retains at most three uncertain snippet candidates in diagnostics, and reports failed/unavailable engines even with nonempty results. The full bounded uncertain set enters the existing result artifact, preserving follow-up recovery without flooding the preview or creating another store. Received DOM tables and omitted copy identifiers supplement article extraction. `lib/search/search_extract_contract.py::EXTRACTION_SCHEMA` owns the helper response: findings require exact inspected-source quotes, deterministic source offsets, and separate unresolved requests. The bounded single helper pass retains original source; invalid/ungrounded output returns raw evidence through the existing fail-soft handler. Full received text and exact quotes prove neither page/website completeness nor semantic entailment. Alternatives rejected: zero-overlap hard rejection loses aliases/languages; treating fetch success as relevance invents verification; another adjudicator model increases cost without recovering lost source. Package/host tests exercise degraded engines, scope violations, late facts, missing fields, false citations and raw-source fallback.

**Automatic evidence admission — Problem:** a generic one-word match could stand in for a substantive query, fetched text could silently upgrade that match, and one-hop links could escape the original site scope. **Decision:** subject terms exclude search operators; partial lexical matches remain explicitly uncertain. Reassess received article text without counting outbound link lists as subject evidence. Bounded recovery uses the original query and freshness when no useful candidates arrive, even if an engine returns unrelated rows; explicit engine selection remains authoritative. Site scopes apply to initial rows and deeper links. Deep crawling uses the remaining search deadline, and uncertain parents cannot amplify junk. Model output preserves source identity, available dates/ranks, uncertainty and coverage; snippets and page excerpts share an explicit presentation budget when one is supplied. Tofu host search automatically uses one 20,000-character content budget across the whole tool call, including batch queries; metadata and vertical results remain visible. The shared presentation owner captures complete received results, uncertain candidates, diagnostics and vertical data before selecting any preview. Serial and streaming cache paths preserve that canonical capture for artifact continuation. Direct-fetch behavior remains unchanged. **Alternatives rejected:** making Deep fetch more junk does not improve precision; strict all-keyword rejection loses valid aliases and multilingual recall; silently broadening queries breaks constraints; buying a new provider or weakening TLS/SSRF is neither necessary nor authorized. This adds no settings, cache or resident pool.

Offline degraded-SERP measurement (20 runs, mocked engine/fetch, no model or
network): 20 generic candidates incurred 20 page fetches before admission changes
and 3 afterward (85% fewer), with no junk promoted into ranked evidence. Median
local pipeline time was 4.750 ms before and 12.482 ms after: explainable evidence
checks add CPU work; this is not a demonstrated end-to-end latency improvement.
A separate 3,000-character payload fixture reduced bounded snippet-only output
from 100,113 to 4,629 total characters; source identity and metadata stay outside
the payload budget. No new resident concurrency or cache is introduced.

Resource measurement: a synthetic 1,000-row two-column table (39,887 HTML
characters) produced 42,677 extracted characters (1.07x), took 0.6664 seconds
with tracemalloc enabled, and peaked at 3,663,523 traced bytes on the verification
host. This measures one received-DOM extraction, not network/LLM latency. No
resident cache/concurrency is added; original fetch byte/deadline, expanded-text,
artifact quota and lifetime bounds remain authoritative.


**Fixed search defaults — Problem:** search had a host tuning layer: four
profiles (fast/balanced/deep/custom), six numeric limits, an LLM relevance-gate
toggle and link deepening, saved in `server_config.json`, shown in Settings and
writable through `update_search_settings`. Under the saved deep profile every
non-`site:` `web_search` in two days of production logs (6 of 6) ended at the
45 s deadline. The gate judged 5 of 7 explicitly requested official
documentation pages irrelevant, and it cost about eleven side-model calls per
search (5,455 input characters each on average) for verdicts the lexical ranker
already provides. Deepening fetched 0 of 4 deeper pages in the logged runs.
**Decision:** search and fetch limits are tofu-search's own defaults; the host
no longer re-declares them, and it keeps the gate off. The fetch blocklist and
the optional search gateway are the only saved search settings. Settings,
the server-config route and `update_search_settings` accept only those: the
route drops retired keys from older clients, and the tool rejects them without
writing. Operators keep the package's `FETCH_*` environment overrides.
With the gate off, `fetch_url` no longer describes it or asks for a relevance
`reason`; its schema shrank from 280 to 217 tokens (o200k) on every request
that offers it.
**Alternatives rejected:** choosing a better default profile keeps four presets
and their controls for one value set; an opt-in gate toggle keeps a control
that measurably removed requested evidence; deleting the gate from the package
removes a feature that standalone callers configure.

Live measurement (16 queries in two phases separated by the 120 s breaker
cooldown, one host, network variance applies): with the deep profile and gate,
the steady-state phase took 17.9 s median (19.6 s mean) and made 87 gate calls
for 8 searches; with fixed defaults it took 4.5 s median (6.2 s mean), made no
gate calls, found the authoritative source for 8 of 8 queries as before, and
delivered about 10% fewer model-visible characters per search. The engine-wave
change in `packages/tofu-search/docs/free-search.md` ("Waiting only for useful
work") alone moved the median to 7.1 s.

**Canonical preview retention — Problem:** representation differences caused false
missing-source hints, while small omitted originals lacked a MODEL recovery ref.
**Decision:** host-only `source_omitted` defaults false; genuine preview producers
opt in. Authenticated non-private omissions retain originals and expose concrete
MODEL refs regardless of size. Lossless `projection_normalized` and duplicate MCP
representations retain canonical evidence separately without prompting recovery.
Application fields grant no provenance; failed retention advertises no ref.
Private child, owner, quota and release rules stay intact. **Alternative rejected:**
full-source comparisons confuse formatting with omission. Tests: `tests/tools/test_hidden_source_provenance.py`.
## Declared shell semantics

Problem: request-owned terminal tools were classified as confirmed writes solely
because their concurrency partition was writable, hiding no-op execution loops.
Decision: `ToolContractV2.shell_command_argument` names a declared string argument;
its private document field is `shellCommandArgument`. Custom-tool callers set
`execution.shell_command_argument`; validation and compilation preserve it through
both explicit and registry catalogs. This metadata grants no execution authority.
The generic progress guard treats these tools like built-in shells: observation,
opaque execution, and confirmed file mutation remain distinct. Exit receipts accept
the built-in terminal marker or a leading `exit_code=N` line. Changed outcomes reset
failure streaks. Alternatives rejected: name/description guessing and declaring all
successful shell calls to be mutations. Neither survives tool renaming or wrappers.

## Command start directory (owner decision 2026-11-12)

Every `run_command` starts in one directory: the task's bound primary root (a
task-owned worktree for isolated work), or the server's working directory when
no project is attached. A command moves only by its own `cd`, which never
carries over to the next call. There is no `working_dir` argument and no
sticky directory. Input repair refuses `working_dir`, `workdir` and `cwd` with
the `cd` that expresses them instead of dropping them
(`run_command_directory_error` in `lib/tools/project.py`).

Judges of where a command runs follow literal `cd`: Git presence
(`git_command_scopes`), the delete and workspace-isolation guards, scoped
guidance, the declared-verifier record (one leading `cd <dir> &&`) and the
`rm` trash shim, which judges a relative operand by the shell's `$PWD`. The
read-only-root refusal and Python environment selection use the directory a
leading literal `cd` chain leaves the shell in (`leading_cd_directory`): the
directory `working_dir` used to name, judged once, in time linear in the
command. A `cd` after another command is not followed there, as it was not
before. When only that leading `cd` moved the command into the read-only
root, the refusal names the writable start directory so the command can be
rerun without the `cd`; a command already starting inside the root keeps the
plain refusal.

Read-only-root admission accepts one verification shape: a pytest run with
`-p no:cacheprovider`, no report, coverage or snapshot-output option and no
output redirection. Admission injects `PYTHONDONTWRITEBYTECODE=1` into the
command environment (it also reaches Python children) unless the command
explicitly sets it false, so pytest's own bytecode and cache writes stay out
of the root. It still executes the project's test code, so this remains a
textual admission policy, not a filesystem boundary. Parameter expansions
(`$VAR`, `$?`, `${VAR}`) and inert arithmetic only produce words and stay
read-only; a command substitution, backtick or process substitution executes a
program and keeps the command write-classified. `readonly_command_verdict`
in `command_analysis.py` owns the admission. Human approval uses
`run_command_requires_approval`, which demotes read-only commands and every
pytest verification run in any cache form. The snapshot/index heuristic
(`_is_destructive_command`) still treats pytest as destructive, so the project
index is invalidated after a test run even though an opaque command is never
snapshotted.

Problem: `working_dir` was a second spelling of `cd` with the same path
tokens. Its only distinct behavior, a per-task sticky directory, was invisible
to the model (the admission freeze always filled the argument, so the
handler's sticky note never fired) and needed call-order planning in the
pipeline and the native gateway. Only local projects honored it: the
no-project runner ignored it and the desktop agent reads `workdir`. Across
1,571 project conversations (150,671 calls), 12,204 of 33,816 `working_dir`
values named the root itself, 21,465 commands still began with `cd <root>`,
and 7,050 calls (4.7%) silently ran in a directory inherited from an earlier
call, 3,729 of them without an absolute `cd` of their own. Decision: one start directory and `cd` for everything else.
Alternatives rejected: keeping the argument without stickiness (still a second
spelling that two runners ignore); rewriting `working_dir` into a `cd` prefix
at input repair (keeps the retired surface alive); dropping it silently (the
command, deletes included, would run where the model did not say). Known
limit: a `cd`-prefixed write is opaque to the undo snapshot
(`_extract_write_targets`), like any compound command. Spec:
`tests/tools/test_run_command_start_directory.py`.


Canonical artifact traversal, signed continuation and query lifecycle follow
[Tool result queries](TOOL_RESULT_QUERY.md). <!-- Evidence note: former docs/evidence/ artifact snapshots cited here were retired from the tree; cited JSON artifacts remain recoverable from git history. -->
