# Free search reliability

## Native multi-engine search

`SearchRuntime::web_search` applies one deadline to provider responses and
optional page acquisition. Results received by that deadline remain available,
with a timeout fact for each unfinished engine and a partial-coverage marker.
SearXNG results retain warnings about unavailable upstream engines. Follow-up
candidates with uncertain relevance remain distinguishable from established
matches. Waiting for every engine can spend the full request timeout and
hide results that already arrived.

The HTTP timeout covers admission, shared route attempts, redirects and body
reads as one operation. Additional transport attempts spend the same budget.
DuckDuckGo's topic answers remain available to unconstrained queries.
Site-constrained and freshness-constrained queries use its web listing alone.
[DuckDuckGo Instant Answer API](https://github.com/duckduckgo/duckduckgo-publisher/blob/master/share/site/duckduckgo/api.tx)

Tool receipts put established search matches before unverified follow-up URLs.
The receipt gives one explanation of source rank, relevance and how to read
snippets. Each result keeps its own URL, provenance and relevance.

The default native engine set includes the independent Mwmbl public index.
Its anonymous v2 search response feeds the common URL and relevance checks.
A Mwmbl result carries a coverage warning when the query requests freshness.
[Mwmbl API v2](https://api.mwmbl.org/api/v2/docs)

Explicit engine selections can use Yahoo Japan's public web-results page. The
parser reads the organic web list with the ordinary destination and site-scope
checks. The runtime identifies itself as TofuSearch, reports upstream rate
limits, and reports unsupported freshness when the query requests it.

The resident model can request independent queries in one `web_search` call.
The owner-bound search host uses the common native search pipeline and
the shared outbound transport. When resident search is enabled, `web_fetch`
is advertised alongside it unless disabled. Focused reads label omitted
passages and omit the redundant navigation link inventory. Binary responses
carry a typed extraction failure instead of byte-like text. Merged HTML table
cells preserve their spans and row groups in the receipt.

For an exact public Ashby posting URL, the page reader verifies the corresponding
listed record in the documented public board feed. Reads for the same board share
one feed response within a batch. Each tool result gives the input posting and
the API evidence URL with that posting's fields and description. An explicit
positive site scope for a known Ashby board also searches its published index.
An internship query excludes records whose published employment type is
different. Candidate snippets include an original matching description line
when available.
Feed failures, incomplete feeds and missing records leave the original page read
available. Greenhouse's public job detail JSON is projected as readable text with
its original posting URL and location fields. Focused posting excerpts retain the
record identity and choose description passages within the request budget.
[Ashby public posting API](https://developers.ashbyhq.com/docs/public-job-posting-api)

For publisher-scoped queries, Wikimedia's public search index can locate a
related article and discover its outbound links to the requested site. ToFu
ranks the actual link labels, applies the scope again to each destination,
and includes article provenance. Web fetch reads the publication itself.
Unscoped queries and reserved hosts skip this route. The shared Wikimedia
host uses the normal network and URL policy. Its Core REST endpoints are in a
published migration period, with replacement URLs being announced by Wikimedia.
[Wikimedia API migration](https://wikitech.wikimedia.org/wiki/API_Portal/Deprecation)

When the article leads to relevant publisher pages with weak link labels,
search can read the best matching publisher page and discover links in its
paragraphs or list items. Destination origin and query scope are checked
again. The receipt identifies the source URL and the link's surrounding
statement. The result retains links from passages that cover the most query terms. A single publisher page read can connect a named person,
project or organization to its official document.

A scoped EUR-Lex query about one numbered act and its legal text
can use the act-by-act Official Journal record. ToFu checks the document
identifier and accepts a publisher canonical URL only when it identifies the
requested original edition. The result carries the publisher's title and
canonical link, plus the published HTML URL for the article-level read.
The EUR-Lex view reads through the end of its HTML head. A verified
record can finish a single-publisher query while other engines are pending.
The Publications Office Cellar catalogue resolves the Official Journal
identifier and supplies the English XHTML item. The catalogue identity and
format lookups run in parallel. The XHTML item must belong to the confirmed
work. Search uses the EUR-Lex view when Cellar cannot confirm the record.
[Publications Office Cellar](https://op.europa.eu/en/web/cellar/the-official-journal-act-by-act)
[EUR-Lex permanent links](https://eur-lex.europa.eu/content/help/data-reuse/linking.html)

Offline verification uses the `http_fetch` Rust tests, the MCP exact route
and owner-isolation tests, and the resident streaming and tools suite.

Tofu-search's search capability must work without paid search APIs, subscription
credentials or a hosted service purchase. Public engines and local extraction
remain the core. A caller may configure a self-hosted SearXNG instance; this is
optional, and deployment resources still belong to that caller. Provider
documentation can inform local algorithms without making that provider a
runtime dependency.

## Pipeline elapsed-time authority

Problem: wall-clock corrections could exhaust a search pipeline budget early
or give later ranking more time than the original request allowed. Decision:
pipeline phase durations and remaining budgets use `time.monotonic()` throughout;
the existing configured deadlines and partial-evidence policy keep their owners.
`tests/test_pipeline_clock.py` verifies forward/backward clock corrections and
real elapsed exhaustion through the public search entry point. Alternatives:
clamping negative durations hides the display symptom but leaves admission
wrong; restarting each phase's timeout grants a second allowance. The separate
HTTP `deadline_ts` boundary still accepts its documented epoch-based input.

Problem: HTTP retry/socket phases already used a monotonic context, but body
reads and the URL fallback chain compared independent epoch clocks. A wall-clock
correction could skip useful fallbacks or admit work beyond the URL allowance.
Decision: `fetch/request_budget.py` also owns the page scope. HTTP attempts take
the earliest page, enclosing request and local request deadline. An external
epoch `deadline_ts` is converted once at entry; internal page calls never round
trip their allowance through wall time. Body reads use that same request clock.
Scopes reset on success, failure and interruption. A nonpositive URL allowance
disables its own cap and cannot extend an enclosing page's deadline. Page scopes
alone do not change direct shared-session retry behavior.

Fallback admission remains cooperative: an active host/browser provider keeps
its own timeout and is not forcibly interrupted. Alternatives rejected:
recomputing epoch deadlines between hops leaves a correction race; independent
per-phase budgets restart the allowance; mutating shared sessions leaks one
request's deadline into concurrent calls. `test_fetch_elapsed_budget.py` covers
both clock directions, HTTP/body/decoder paths, fallback admission, independent
concurrent pages, disabled caps and scope release after interruption.
Admission checks also run between public readers, live-browser/cookie identity
paths and anonymous HTTP. An exhausted hop cannot initiate another identity
attempt, and a `deadline` diagnosis explains that stop. Existing browser-first
and cookie-first order, received authentication-refusal evidence and successful
late receipts remain intact; deadlines do not grant or broaden access authority.

Problem: ordinary and decompression-recovery responses duplicated body handling.
Malformed length headers or a control interruption could bypass closure, a
failed close could replace the read failure, and the retry skipped declared-size
validation. Decision: `fetch/http_response.py` owns admission, byte/time checks,
buffer release and one close attempt for every received response. The HTTP owner
keeps proxy selection, the single decoding retry and the public `HttpError`
identity. Received HTTP refusal evidence keeps precedence over a body timeout.

The consumer drops incomplete buffers before propagating errors or retrying,
including when a diagnostic receipt retains the exception traceback. A close
failure after a successful read still fails the request. An ordinary close error
is logged without replacing the read failure; an interruption takes precedence
over an ordinary failure, and the first control signal is preserved.
Alternatives rejected: duplicating `finally` blocks leaves validation drift;
catching only `Exception` misses interruption; retaining chunks in an extracted
helper's traceback keeps failed transport data alive. The response-lifecycle
suite verifies both ordinary and recovery paths, original error identity,
response closure and payload release while error receipts remain live.
In a controlled four-chunk failure (64 KiB each), retained consumer payload fell
from 262,144 bytes to zero while both old/new error receipts remained live.
Successful responses retained byte-for-byte output and one close attempt.
This measures consumer-owned transport buffers, not process RSS or payloads
that a separate transport implementation may retain in its own traceback.

## Search phase ownership

Problem: engine authority, optional scoring and result diagnostics were embedded
in the worker orchestration loop. Decision: `search/engine_selection.py` builds
an explicit plan from borrowed request-owned providers and engine functions;
`ranking_phase.py` applies scoring without upgrading uncertain evidence;
`diagnostics.py` projects the final received facts. The orchestrator retains
phase order, worker lifetime and the public result class. Alternatives rejected:
separate pipelines per engine duplicate retrieval/settlement, while a generic
pipeline framework hides the existing early refusals and failure precedence.

The same selection owner plans configured gateway sources and deferred free
engine waves. Request configuration, gateway function and tag prefix are
explicit inputs, preserving caller patches and avoiding an import cycle through
the engine package. The orchestrator retains gateway fallback/parallel/off
policy and provider-body Race-to-N behavior; diagnostics count engines actually
started. The gateway policy and concurrent-import suites verify these seams.

Candidate accumulation has one call-local canonical URL index in
`search/candidates.py`. Problem: separate seen-URL and result maps could diverge
when malformed source metadata failed validation; in-place duplicate merging
could also expose half-accepted corroboration. Decision: publish a new URL only
after its evidence fields validate, and merge duplicates into a temporary row
before updating the original identity held by fetch receipts. Invalid source
contributions remain visible as engine errors and do not poison independent
evidence. Alternatives rejected: reserving a URL before validation loses later
sources; replacing the published object disconnects in-flight fetch receipts;
swallowing malformed fields silently invents source evidence. Provider-owned
rows remain unchanged. The candidate accumulation and race suites verify these
boundaries through the public search entry point.
Provider-crawled bodies pass through the same candidate owner: snippets-only
requests remove them, full requests clip them to the page allowance, and valid
duplicates can enrich a representative without starting another fetch.

**Problem:** cross-engine duplicates previously replaced title and snippet
independently when another provider supplied longer text. A generic listing for
the same URL could erase a more useful short listing, and two partial listings
could be spliced into a subject match neither provider actually supplied.

**Decision:** compare the existing relevance classifier's SERP-only evidence
classes for each complete received title/snippet pair. Replace the pair, source
and source rank together only when the incoming class is stronger; retain the
first observation on a tie. A fetched/provider body cannot decide which SERP
was received. The same URL's source votes, independent page body and published
row identity still merge through the existing candidate owner. The raw engine
breakdown snapshots each received URL/title/source, so replacing the mutable
representative cannot rewrite a previous engine's history. A lexical class
is not a judgment of truth or a semantic translation: equal-class translations
remain uncertain and the tie does not prove which is better. A higher lexical
class can still favor wording that repeats the query over a more informative
paraphrase; this rule does not solve semantic ranking.

**Alternatives rejected:** choosing longer fields loses evidence; combining
fields creates an unobserved listing; retaining all duplicate URLs as independent
results double-counts source evidence. This adds no fetch, engine, authority,
network policy, parameter or cutoff. `tests/test_cross_engine_listing_merge.py`
replays labeled synthetic listings in five English/technical, Chinese, Japanese
and Spanish cases, each in both arrival orders. On those adversarial inputs,
fact-at-rank-1 was 0/10 before and 10/10 after; mean reciprocal rank was
0.000 and 1.000; exact title/snippet/source fidelity was 0/10 and 10/10.
A competing discussion result is included, and a mere URL in the candidate
pool is not counted. These are controlled regression measurements, not live
availability, source truth, or a general search-quality estimate.

## Waiting only for useful work

Problem: an engine wave waited for its slowest engine. On a host whose only
route out is an HTTP proxy, Marginalia's shared public API failed after its
10 s request timeout (the direct fallback fails name resolution at once), Brave
answered HTTP 429 and DDG-API HTTP 202, while Bing and DDG-HTML answered within
1-2 s. Every wave waited 11-13 s. The breaker did not bound this in a
long-running host: after its 120 s cooldown it reset to closed, so the next
three searches each paid the full failure again. Over two days of production
logs (66 searches) the median engine phase was 11.9 s, and only Bing and
DDG-HTML ever returned rows.

Decision: an engine whose most recent request failed runs as a probe. The wave
calls it but stops waiting once the other engines have answered. This covers a
cooled-down breaker, which is half-open (one failed probe re-opens it for
another cooldown, any success closes it), and an engine that failed once before
tripping, so after a restart only the first search pays for a dead engine. A
probe that answers in time contributes normally. At the wave boundary, completed
but not yet consumed futures are collected; an unanswered running probe is
reported as `engine_unavailable[name] = 'recovery_pending'`, while a queued
probe cancelled before it starts is `recovery_cancelled`. These are snapshots,
not the eventual outcomes: a running worker still settles its breaker in the
background. `circuit_open` is reserved for an actual breaker skip. When every
engine in a wave is probing, the wave waits as before, so a fully recovering
host still gets results. A healthy engine that fails once loses at most the
late results of the next search. The shared network route owner retains its
existing single-flight probes; the engine breaker itself does not serialize
concurrent queries or share one query's result with another.

The native Rust wave now ports the core policy (2026-12-06), corrected on
2026-12-07: a process-global per-engine last-failure map keeps an engine in a
120 s probe window; the wave stops waiting once at least one engine has returned
a nonempty result and every remaining engine is a probe. Unfinished probes are
reported as `engine_unavailable[name] = 'recovery_pending'`. It does not
reproduce the legacy engine breaker's queued-probe `recovery_cancelled` label or
its background settlement of a dropped probe.

Only a real engine error records a failure. A request that merely outlived the
5 s discovery deadline is not demoted: one cold start previously hid Wikipedia
from every following query in the shared host used by the live harness, which
made HKO fall from 2/2 facts to 1/2 with zero sources. The evidence pass stops
starting new reads at a 9.5 s search target after discovery; a read already in
flight may still finish, because discarding a page that is about to supply exact
evidence is worse than a few extra seconds. HKO now records 2/2 facts, 6 sources
and 15/19 coverage at 9.2 s. `scan` pays only the discovery budget. The probe
test is `failed_engine_becomes_a_probe_and_does_not_hold_the_wave`; the timeout
test is `a_wave_timeout_does_not_demote_the_engine_for_later_queries`.

The WCAG gap that run exposed is now covered by a content lane and a shared
coverage stop rather than a global timeout. The managed search retries a
keyless engine through the ordinary HTTP client when the shared route authority
has no route (Mwmbl was returning `RoutesExhausted`). Free discovery and
keyless Exa MCP's `web_search_exa` start together; the content lane wins only
when its text covers every facet, otherwise the free/official rows are kept and
its text is merged. Page titles and exact headings count as document-level
coverage. Before any network call, the owner evidence archive is checked, and a
query with complete prior coverage returns the exact archived dossier. The
evidence pipeline uses one stop condition, `evidence::coverage_complete`:
candidate reads start together and stop being consumed as soon as every facet
has an exact passage, remaining reads are cancelled, standalone Markdown links
do not count as coverage, and official routing is an enrichment beside readable
candidates rather than a gate.

The twelve-case v2 cohort (v1 plus RFC 9110, Python 3.13, WHO malaria, NTA
Japan, Grundgesetz Art. 1, SEC Rule 10b-5) returns 24/24 facts, 0 errors, and a
**1.9 s mean**; Pi returns 24/24 at 2.7 s. Tofu keeps 12/12 authority hosts;
WCAG is 2.0 s at 10/10, EU 1.6 s at 8/8, and BOE 2.7 s at 9/9. Free engine rows
observed before the content-lane winner are merged, so their host hints are not
lost. Repeat queries reuse exact archived evidence: EU 466 ms, PostgreSQL
46 ms. The Exa free tier is
rate-limited and is not a mandatory paid API.

A loopback HTTP proxy is treated as the local network authority: destination
names are resolved inside its tunnel instead of by the system resolver. On this
host the system resolver returns poisoned answers for `en.wikipedia.org` while
the same proxy reaches it, so resolving locally turned a reachable page into a
timeout. A remote proxy still gets the local SSRF preflight.

Wikipedia is a default keyless engine; Hacker News and Stack Overflow remain
explicit choices so they do not add latency to every general query.

## CJK query routing and SERP admission (2026-12-07)

Problem: a Traditional Chinese HKO query was sent to Bing's `zh-CN` market
because the script check treated every CJK query as Simplified. On the measured
route that market answered with query-unrelated SERPs (chemistry, bleach or
unrelated current pages), and the English-only unrelated-SERP guard had no
distinctive identifier to reject them because a CJK query produces no Latin
product/version tokens. The poison rows were then read as evidence, hiding the
real source.

Decision: `bing_market_for_query` uses the query script. Traditional Chinese
markers select `zh-HK`/`zh-hant`, Simplified or neutral text selects
`zh-CN`/`zh-hans`, and kana selects `ja-JP` even when the UI language says
`zh`. `ensearch=1` remains only for `zh-CN`, where it avoids the domestic
index's multi-token truncation; it is never sent to `zh-HK`, where it would
force an English search for Traditional text. `unrelated_serp_evidence` adds
CJK subject bigrams to its identifiers and matches them as substrings of the
row's normalized CJK run, so a Chinese engine batch that shares no subject
bigram is marked `unrelated_serp` and is not admitted. This is a relevance
gate, not a claim that the remaining rows are correct. Tests:
`detects_unrelated_cjk_serp_by_subject_bigrams` and
`bing_market_and_web_operators`.

Race-to-N previously waited for twice the requested result count of any fetched
page, adjusted by a pool-size heuristic. Fast off-topic pages could satisfy it
while the relevant pages were still downloading, ending the search with nothing
usable to deliver. It now waits for the requested number of pages that
`quality.is_established_evidence` would deliver, the same predicate that later
separates delivered results from uncertain candidates; the wave still ends at
the search deadline when fewer exist.

Alternatives rejected: a shorter engine timeout is a tuned value that also cuts
off slow healthy engines; removing failing engines from the default set loses
them when they recover or on hosts where they work; a fixed fraction of answered
engines is another threshold. Reporting a pending request as an open circuit
also invents an outcome; discarding completed but unconsumed futures loses
received evidence. `engine_error_facts` adds only safe typed timeout and HTTP
status facts to the existing per-engine errors. The model formatter shows these
facts without copying arbitrary exception text, and never infers global routing
failure from provider refusals. The existing aggregate reason vocabulary and
list-compatible result are retained for older clients. `tests/test_recovery_observation_truth.py`,
`tests/test_recovery_probe_wave.py`, the breaker cases in `tests/test_engines.py`,
`tests/test_orchestrator_race.py`, host handler delivery and the shared-network
recovery boundary verify these distinctions. No retry, cooldown, limit, route,
or result-ranking policy is added.

## Query length admission

Problem: a slide-research caller sent its whole 3,510-character brief as a
query. As 15.9-16.4 KB request URLs it was refused by every engine:
HTTP 414 from DDG-API, Brave, Marginalia and SearXNG, HTTP 400 from Bing and a
DDG-HTML transport failure. Three refusals in a row opened each engine's circuit
breaker for 120 s, so concurrent valid searches lost those engines as well.

Decision: `perform_web_search` refuses a query longer than `MAX_QUERY_CHARS`
(400 characters, surrounding whitespace excluded) before engine selection. The
empty result carries `_search_diag.reason == 'query_too_long'` with a detail
naming the length and the limit, and the formatter asks for keywords. No engine,
provider or circuit-breaker state is touched. Brave documents `q` as 1-400
characters in its web-search skill reference. Preparing every engine's request
URL offline (the same parameters, `requests` encoding) gives at most 475 bytes
for 400 ASCII characters, 3,680 for CJK and 4,875 for 4-byte characters, well
below the 8 KB request-line defaults of nginx and Apache.

Alternatives rejected: truncation silently changes what is searched; a
per-engine byte budget still sends paragraph-sized queries to some engines and
returns nothing actionable. Brave's further 50-word cap is not enforced: CJK
text has no word delimiters, and the observed failure was length.
`tests/test_query_length_admission.py` verifies refusal before any engine, an
at-limit query reaching the engines, and the formatter's guidance.

## Admitting a free source

**Problem:** a successful HTTP response can contain a structurally valid result
list for another topic. The page title and search field can still echo the
original query. Transport success, parsed result count and query echo therefore
cannot establish useful search coverage.

**Decision:** inspect received result content and preserve failed attempts when
qualifying a new source, endpoint, region or transport. Every received engine
batch, including DDG/Brave retries and browser recovery, passes the same
identifier-based unrelated-SERP admission as the first wave before fetch or
ranking. Before that check, each listing is evaluated against the call-bound
canonical `skip_domains` operator policy, including its fail-closed treatment
of indeterminate URLs and rules. Blocked listings cannot vouch for the rest of
the batch; neither their title, snippet, URL nor provider body reaches the
check or its diagnostics. The original batch still goes to the existing
candidate accumulator after the check, where the same policy is reapplied;
this preserves original source ranks, duplicate observations and site
constraints rather than renumbering filtered rows. Per-engine
`engine_blocklist_rejected` counts are observations, including duplicates and
rows also outside site constraints, not URLs or evidence of a network request.
Empty and all-blocked responses remain distinct.

A wholly unrelated remaining batch is diagnosed and excluded; a mixed batch
with an allowed identifier remains eligible under the existing per-result
verdicts. This does not add an identifier rule, make a lexical match factual
proof, or guarantee that unrelated allowed rows are never fetched.
`tests/test_skipdomain_serp_admission.py` exercises this ordering, source
attribution, encoded bans, duplicates, and first/recovery waves with DNS and
socket calls forbidden. `tests/test_recovery_unrelated_serp_gate.py` also
exercises all three recovery paths without network.
Compare representative queries on the same declared route and retain the original response evidence.
A host alias that redirects to the same service is not an independent source;
a different serialization of the same listings does not improve coverage.
Keep transport outcomes separate from lexical uncertainty and factual support.
Missing a benchmark's reference URL does not prove a result is irrelevant.

**Alternatives rejected:** filtering the accumulator's input before the batch
check would renumber provider ranks and discard original observations; keeping
banned listings in the check lets them authorize unrelated rows. Also rejected:
changing defaults from one successful request, treating query echo as a
relevance check, or adding retry paths solely because another implementation
lists them. Community implementations inform hypotheses;
their availability claims still need verification on the intended route.

## Source URL fidelity

Problem: Bing wraps organic result addresses in URL-safe Base64, while an
ordinary Base64 decoder can discard `-` and `_` or fail to decode them. Matching
`/ck/a` anywhere in a path also mistakes unrelated source links for redirects.

Decision: unwrap only the exact `/ck/a` path on the known Bing web hosts or a
relative link to that endpoint. Decode one `a1`-prefixed payload with the URL-safe
alphabet and strict UTF-8, once. Preserve the decoded destination's path, query,
fragment, Unicode and percent escapes. Ambiguous parameters, invalid encodings
and non-HTTP destinations are dropped. Ordinary source links remain unchanged;
the fetch layer still owns address admission and redirect checks.

Alternatives rejected: replacing invalid bytes, removing arbitrary payload
characters, recursively decoding nested links, or applying Bing's syntax to
other sites can silently change the cited source. The alphabet and endpoint
boundary are informed by [DDGS's Bing parser](https://github.com/deedy5/ddgs/blob/main/ddgs/engines/bing.py)
and [SearXNG's Bing parser](https://github.com/searxng/searxng/blob/master/searx/engines/bing.py).
`tests/test_bing_url_fidelity.py` checks exact source preservation and delivery
through the public search pipeline. This parser repair adds no network request.

## Anonymous HTTP protocol compatibility

Problem: an HTML search endpoint can return challenges or timeouts on one
transport while completing the same query over another. Retrying the same
HTTP/1.1 request does not necessarily recover useful evidence.

Decision: DDG HTML uses HTTPX with HTTP/2 negotiation through the existing
search envelope's transport port. The query, freshness, parser, engine
selection, throttle, circuit breaker and ordered proxy attempts keep their
existing owners. Other engines retain their current transport. The
[HTTPX protocol contract](https://www.python-httpx.org/http2/) includes HTTP/1.1
negotiation when an origin lacks HTTP/2; selecting HTTP/2 is not proof of the
protocol actually used or of search availability.

The adapter consumes the envelope's explicit proxy mapping, including its
direct-route marker. Environment proxy resolution applies only to an
environment-owned route; HTTPX cannot independently override that selection.
TLS verification stays enabled, including configured `REQUESTS_CA_BUNDLE` /
`CURL_CA_BUNDLE` trust roots for both the destination and an HTTPS proxy's outer
TLS connection. Redirects are not followed. Only HTTP 200 can
complete a search; 202, 204, partial responses and redirects remain failures.
Transport errors retain the common connection/timeout distinctions without
exposing private exception text.

Parallel proxy attempts use the shared context-copying submission owner.
Problem: bare worker submission lost bound request configuration and context.
Decision: preserve the caller's context for every alternate, including parsing
and throttling. Reading process defaults in those workers is rejected because
it can apply another request's policy. `tests/test_proxy_race_context.py`
verifies concurrent alternates against a distinct process default.

HTTPX and its HTTP/2 support load on the first applicable request. One admitted
search attempt owns one transient client and response, which close before
parsing. Decoded HTML is capped at 2 MiB; unsuccessful statuses and explicit
challenge headers do not require body download. Requests share the existing
20-second engine ceiling, shortened by the caller's search budget; no subsequent
attempt starts after that deadline. Chunk checks enforce the remaining budget
between reads. Socket-phase timeouts still are not hard cancellation of a
running network operation. No persistent client cache, cookie jar or new
background worker is created.

Alternatives considered: header-only changes did not consistently recover the
observed failures; adding a browser or native fingerprint library would add
another runtime lifecycle. The HTTP/2 transport preserves the existing engine
and parser rather than adding another search service. The investigation was
informed by [DDGS's HTTP client](https://github.com/deedy5/ddgs/blob/main/ddgs/http_client.py),
but that implementation is not a dependency.

`tests/test_search_http2.py` exercises real HTTPX response lifecycles with
controlled I/O, public search delivery, proxy/CA policy, byte limits, error
classification and cumulative attempt budgets. Live comparisons must retain
actual negotiated protocol, outcomes and failures in alternating fresh
processes. Small paired probes establish compatibility on the measured route,
not broad search-quality superiority.

### Same-engine endpoint recovery

Problem: DDG HTML and Lite can fail independently on the same configured route.
A working Lite response uses a different table layout; treating it as HTML
results loses its evidence.

Decision: the common HTTP envelope admits DDG Lite as an alternate for the
existing `DDG-HTML` engine. Read timeouts, challenges and retryable origin
statuses may advance to it. Proxy connection/authentication errors keep the
existing route policy. A completed result or genuine empty stops recovery.
The alternate replaces the repeated HTML request after HTTP 202; both endpoints
share the query, freshness, throttle, selected proxy and original deadline.
Neither endpoint creates another engine vote, worker pool, cookie session or
paid dependency. The envelope observes one final engine outcome.

The browser and HTTP paths use one parser for both layouts. Lite snippets stop
at the next result so one page cannot inherit another page's evidence. Ads are
excluded, and only DDG's redirect URLs are unwrapped, once: percent escapes and
ordinary destination query parameters must survive.

Alternatives rejected: restarting a budget for Lite, reporting it as an
independent source, repeating completed searches, or adding a separate retry
loop outside the common transport owner. DDG's two no-JS surfaces are described
in the [SearXNG engine reference](https://github.com/searxng/searxng/blob/master/searx/engines/duckduckgo.py).
`tests/test_ddg_endpoint_recovery.py` covers public delivery, source constraints,
failure accounting, deadline exhaustion and snippet/URL fidelity. Package tests
reject unmocked HTTPX network attempts even when product error handling catches
them, so a blocked live request cannot masquerade as an offline regression pass.

## Anonymous page-fetch recovery

Problem: urllib3 classifies a timeout waiting for a proxy's CONNECT response
as a read error. A separate `read=1` ceiling abandoned two failed handshakes
even when the existing total retry allowance and deadline permitted another
attempt. This can happen before origin TLS or any origin GET. Increasing the
connection wait alone did not reliably recover the observed failures. Status
retries could also sleep for an origin's arbitrarily long `Retry-After` value.

Decision: `fetch/request_budget.py` supplies the existing pooled adapter's
retry policy and request-owned socket timeout. Scoped anonymous `do_request`
GETs share the adapter's existing two retries across connection, pre-body read
and status failures: each adapter send permits at most three attempts, not a
separate allowance for each error type. `FETCH_RETRY_LIMIT` is the shared count
owner. Proxy selection, redirects and the existing decoding retry retain their
own bounded dispatches within the same deadline. Successful
responses and non-retryable statuses add no attempt;
body-transfer failures retain their existing failure/decoding behavior. The
configured proxy plan, TLS verification, redirect address checks and byte caps
keep their current owners. No engine, paid service, persistent state, pool or
background worker is added.

One monotonic request context bounds successive attempts to the lesser of
`timeout * 3` and the caller's absolute deadline. Retry clones and redirects
use the remaining time, and no later attempt starts after it expires. An
unaffordable status retry returns the received HTTP status for normal response
closure; affordable `Retry-After` delays are honored. The context resets on
every exit and does not change concurrent calls or direct shared-session users,
including the separate publication-date prefix lookup.

These remain cooperative bounds. Requests/urllib3 socket timeouts cannot
hard-cancel a running read or body drain; body chunk checks and the outer
caller's lifecycle still apply. A persistently failing route can spend more
of the original budget before returning failure, leaving less time for later
fallbacks. No global retry count or URL deadline is increased to hide that
latency tradeoff. See the official
[Requests timeout semantics](https://requests.readthedocs.io/en/latest/user/advanced/#timeouts)
and [urllib3 timeout and retry contracts](https://urllib3.readthedocs.io/en/stable/reference/urllib3.util.html).

Alternatives considered: raising the fixed connect timeout prolonged observed
failures without reliable recovery. Replacing the HTTP client or enabling
HTTP/2 did not consistently recover observed proxy CONNECT failures, which
occur before the origin protocol is negotiated. Mutating shared adapter
settings would mix concurrent callers; an outer retry loop would duplicate
urllib3's counts and response ownership. Tests use owned local HTTP servers to
exercise recovery after two failures, a shared total across mixed error types,
unchanged unscoped session behavior,
status preservation/closure, expired redirects, truncated bodies and concurrent
deadlines. Alternating live probes must retain every failure and phase timing;
successful recovery on one route does not establish overall search superiority.

## Anonymous browser route and response admission

**Problem:** anonymous Playwright contexts ignored the configured search proxy,
so HTTP could load a client-rendered shell through a working route while its
browser recovery used a different route. The pool also extracted answered HTTP
error pages. The upper fetch wrapper already rejects recognized short challenge
text, including an observed Access Denied response; longer or unfamiliar error
bodies cannot rely on that vocabulary guard alone.

**Decision:** the common `ProxyModeManager.fetch_attempt_plan` owns the HTTP and
browser host identity and ordering. `fetch/browser_proxy.py` uses that plan's
first route, including its learned preference and request-bound config, for one
anonymous browser context. Requests resolves environment proxy/scheme/NO_PROXY
for the initial URL. Explicit and learned direct routes preserve their existing
meaning. Redirects/subresources then share the context route: this is not a
per-resource implementation of Requests environment matching. No route race,
retry, browser process, persistent state or timeout is added. Authenticated
fetch/search retain their source-specific proxy; PDF rendering remains separate.

The [Playwright proxy API](https://playwright.dev/python/docs/network#http-proxy)
requires HTTP(S) credentials in separate fields. URL userinfo is decoded there,
never retained in the server address. Invalid/unsupported configurations fail
before context creation with a credential-free error. Unauthenticated SOCKS5
and SOCKS5h map to Chromium SOCKS5; authenticated SOCKS5 fails closed because
[Chromium does not implement it](https://chromium.googlesource.com/chromium/src/+/HEAD/net/docs/proxy.md#SOCKSv5-proxy-scheme).

`fetch/document_response.py` observes only navigation for the main frame during
each read. A new request invalidates the previous receipt immediately, including
when no response arrives; a late response for an older request cannot restore it.
Source projection requires the current request's response to be successful and
to remain the same generation through extraction. A later
successful navigation within the original wait can recover an earlier error;
iframe and resource errors do not change admission. Listener retirement precedes
context closure on success, failure and cancellation. This does not replace
challenge/login/readiness checks or prove semantic relevance.

**Alternatives considered:** browser-global proxy options would mix concurrent
callers and authenticated contexts. A new failover loop would duplicate HTTP
route ownership and cost. Text-only error matching misses arbitrary HTTP error
bodies; checking only the first response would reject legitimate later recovery
and accept later failures. Additional waiting or retries would mask the existing
deadline rather than fix route propagation or response admission.

Verification: `test_browser_proxy.py`, `test_fetch_proxy.py`,
`test_rendered_page_source.py`, and opt-in `test_browser_proxy_integration.py`.
The real-browser fixture serves a reserved destination through an owned local
proxy, with/without authentication, and checks error/recovery/subresource cases.
Public availability remains separately measured: propagating a proxy did not
recover the observed public biography page, which answered 403 or timed out.
No general search-quality or site-access improvement is inferred from that run.

## SearXNG response and recovery contract

Problem: accepting the first nonempty response let generic listings prevent
recovery through another configured instance. Treating arbitrary HTTP 200
pages or failed upstream searches as empty successes concealed lost coverage.

Decision: use the existing lexical evidence classifier and site-scope policy
before ending instance recovery. Try the next eligible instance when the first
only supplies uncertain candidates; keep those candidates if no stronger
response arrives. Queries, freshness and configured engine restrictions stay
unchanged. This can spend more of the existing deadline on a weak response;
it adds no instances, worker pools, background refresh or persistent state.
Explicit Web engine selections still cannot widen to other engines.

The [SearXNG API](https://docs.searxng.org/dev/search_api.html) can disable JSON
output. A 403 or 406 without an authoritative challenge header permits one HTML
attempt. A valid JSON response, including an empty list, completes that
instance's attempt and is not repeated as HTML. Rendered search pages are
recognized from the upstream
[results template](https://github.com/searxng/searxng/blob/master/searx/templates/simple/results.html)
and [empty-state structure](https://github.com/searxng/searxng/blob/master/searx/templates/simple/messages/no_results.html),
independently of language and page length. Unknown success-shaped pages,
malformed JSON/records, HTTP 202, challenge pages and empty responses with
upstream failures remain failures.

Partial results survive upstream errors. The
[engine-message structure](https://github.com/searxng/searxng/blob/master/searx/templates/simple/elements/engines_msg.html)
and JSON `unresponsive_engines` mark `upstream_unavailable`; unsuccessful
instance attempts mark `instance_failures`. The package's existing diagnostics
and formatter carry these static warnings through host serial/streaming
previews, cached observations and retained evidence. Raw upstream error text is
not exposed. A snippet about bot challenges remains searchable content.

Alternatives rejected: accepting every HTTP 200 as success; discarding all
results when one upstream fails; changing query terms or widening sources to
manufacture hits; adding paid APIs as a reliability requirement.

## Resource ownership and verification

The configured instance list is snapshotted and deduplicated. Existing attempt
counts remain bounded to four public instances, or the preferred instance plus
two public fallbacks. Each decoded response is capped at 2 MiB and closed on
success, parse failure, oversized bodies and elapsed-budget failure. No next
request starts after the adapter's remaining budget. The outer search deadline
continues to bound caller waiting; Requests socket inactivity/retry behavior
does not constitute hard cancellation of an already running network call.

`tests/test_searxng_recovery.py` provides controlled source-order, partial
coverage, malformed-response, scope and resource specifications.
`tests/test_searxng.py` preserves genuine empty and circuit behavior.
The host's `tests/tasks_pkg/test_search_compact_previews.py` verifies diagnostic
delivery in both execution lanes and retained evidence.

These offline checks establish behavior, not live availability or superiority.
Live qualification must use the effective deployment proxy/browser configuration
and retain per-query failures. A healthy public-instance listing does not prove
that the deployment's egress can access it.

## MCP fetch failure observations

Problem: the common fetcher records why a source was unavailable, but the MCP
adapter discarded that evidence and described browser recovery as generally
successful even when its optional capabilities were absent.

Decision: pass a request-local diagnostic mapping through the existing fetch
call and project only known reason categories and valid HTTP status tokens
into the unavailable text reply. Keep raw exception details and response
headers out of the model-facing message. Unknown categories retain a generic
failure; successful extraction or browser recovery returns the original text.
Tool discovery states the optional browser/enhanced PDF layout requirements,
included local text-PDF capability and access limits.

`fetch/diagnostics.py` owns this safe projection for all delivery adapters.
The native agent diagnostic also sends it in `fetch_failure`, instead of
discarding the cause with worker timing metadata. Otherwise a model receives
the same generic failure for an HTTP refusal and a transient timeout, which
can waste its fixed call budget retrying an unchanged refused source. Known
reason tokens determine any HTTP status; inconsistent raw fields and unknown
causes cannot override that evidence. Internal details and headers stay out.

Alternatives rejected: another network probe to explain a failed request,
automatic retries based on a response header, raw provider-error forwarding,
or an unconditional browser-success promise. The change adds no requests,
workers, cache entries or capabilities. The output remains text under the
existing MCP schema. Real MCP calls in `tests/test_mcp_tool_calls.py` verify
failure propagation, private-detail exclusion and successful recovery;
`tests/test_mcp_server_smoke.py` checks both supported protocol surfaces.
`tests/test_fetch_failure_observation.py` verifies the common public boundary;
the host's native callback tests verify actual tool-result delivery and secret
exclusion. No new network call, retry policy, dependency or resident state is
introduced.

## Retrieval reliability, keyless APIs & depth controls (2026-12-01)

**Problems observed live:**
1. Sending `mkt=zh-CN&setlang=zh-hans` to Bing without `ensearch=1` routes to
   Bing's domestic China index, which silently truncates multi-token queries to
   the first token and drops foreign `site:` scopes.
2. `fetch_url` ran blocking `socket.getaddrinfo` twice per request (`_should_fetch`
   and `_SSRFGuardAdapter.send`) and blocked GFW-poisoned RFC 4380 Teredo AAAA
   records (`2001::/32`) on external hostnames, causing 25 s timeouts on
   Wikipedia and false `ssrf_blocked` refusals on Hacker News.
3. `api.marginalia.nu` retired (10 s read timeouts); `export.arxiv.org` over
   plain `http://` failed while `https://` succeeded; Yahoo Finance `query1`
   rate-limited while `query2` answered; `searxng.py` forced `proxies=` even
   under Tofu's managed transport and capped self-hosted instances at 2.0 s;
   browser search fallback only parsed DuckDuckGo HTML.
4. High-value public documentation/Q&A sites (Wikipedia, Stack Overflow,
   Hacker News, GitHub Issues/PRs/Releases, DOI/OpenAlex papers) failed HTML
   scraping with 403/429/SSRF while their official keyless JSON/RSS APIs answer
   in ~1–2 s with a compliant User-Agent.
5. Agents had no cheap snippet-only scan mode or on-demand 1-hop deepening on
   `web_search`, and no zero-LLM-cost lexical focused read on `fetch_url`.

**Decisions:**
- Send Bing's protocol flag `ensearch=1` for `mkt=zh-CN`; migrate Marginalia to
  `https://api2.marginalia-search.com/search` (`API-Key` header, optional
  `TOFU_SEARCH_MARGINALIA_API_KEY`); omit explicit `proxies=` in `searxng.py`
  when managed transport owns routing and allow up to 8 s for self-hosted
  `searxng_url`; fall back to Bing International HTML in `browser_fallback.py`
  when DDG HTML parses to 0 results; switch arXiv to HTTPS with OpenAlex
  fallback across `arxiv`, `doi`, and `semantic_scholar`; add `query2` failover
  for Yahoo Finance.
- Scope SSRF hostname memoization per fetch call (`verified_host_scope()`) so
  the initial host is resolved once while redirect targets still resolve
  freshly, and ignore RFC 4380 Teredo (`2001::/32`) only on DNS-resolved
  hostnames (never literal IPs or private/loopback/RFC-6598/metadata ranges).
- Author structured API & RSS/Atom parsers/formatters in Rust
  (`rust/src/json_lite.rs`, `rust/src/structured.rs`), register 5 keyless
  official API readers (`WikipediaReader`, `StackExchangeReader`,
  `HackerNewsReader`, `GitHubApiReader`, `OpenAlexPaperReader`), add keyless
  `news` (Google/Bing News RSS) and `reference` (Wikipedia EN/ZH) vertical
  domains, and upgrade `code` vertical with `crates.io` + free-text GitHub and
  Stack Overflow search.
- Expose `depth` (`scan|standard|deep`) on `web_search`, zero-LLM-cost lexical
  `query` on `fetch_url` (retaining full lossless source as artifact), and
  cross-query verbatim-body deduplication in batch `web_search` previews.
- Ship read-only diagnostic `debug/inspect_search_health.py`.

**Alternatives rejected:** solving or bypassing CAPTCHAs/Anubis PoW on dead
public SearXNG mirrors; disabling SSRF checks behind proxies; relaxing
`max_chars=0` preview-cache isolation (would risk stale truncated previews for
direct full-source reads); authoring new backend parsers in Python instead of
Rust.

## Evidence-first search depth (2026-12-05)

**Problem:** the native `web_search` adapter parsed `scan|standard|deep` but
only `scan` had behavior on the production path: managed search returned six
snippets, and the model had to discover, choose and fetch each page in later
turns. The depth controls restored on 2026-12-01 were not wired to native page
reads. Discovery metrics such as reference-URL hit@6 cannot show whether the
returned pages contain the asked fact, so a ranking win could still deliver a
shallow answer.

**Decision:** `standard` now reads every returned result through the separate
public/browser page reader and returns an evidence dossier before the ordinary
search receipt. The dossier contains:

- query facets: quoted phrases, numeric/version identifiers (`2.5.8`,
  `39/2015`, `2023-2854`) and the remaining subject terms;
- exact supporting passages with character offsets into the extracted text;
- per-facet coverage, explicit gaps and conservative year-value conflicts;
- one additional passage from an independent host when the output budget
  permits corroboration;
- the failure reason for each unreadable source.

`deep` adds one hop: from each read page it follows the strongest outbound
link whose URL or anchor matches the query, and labels the resulting evidence
with its parent (`Via:`). The bound is structural—one link per parent page—not
a tuned top-k cutoff. `scan` keeps the previous snippets-only behavior.
Resident search still obtains candidate URLs from the managed host; the host
returns structured rows and never fetches candidate pages through the search
transport, preserving the network authority split in `docs/NETWORK.md`.
The pure-Rust `evidence` module owns facet extraction, passage selection,
coverage, conflicts and formatting; the core tool owns network reads.

**Alternatives rejected:** enabling page fetches inside managed search would
reuse the search-provider route for arbitrary public reading, which the network
authority assigns to the public/browser reader. Keeping snippets as the default
saves bandwidth but spends a model turn per source and still answers from
teasers. Asking a model to summarize each page would invent a second evidence
owner and could not preserve exact offsets. A fixed number of second-hop pages
would add a tuning knob; one strongest link per parent is derived from the
source graph itself.

**Limits:** lexical facet matching is not semantic entailment. Extraction can
omit a sentence, a page can be blocked, and the output budget can drop
corroboration; a missing facet is unknown coverage, never proof that the fact is
absent. The dossier is a reading aid, not a truth verdict. Cost moves from one
model/tool turn per source to one parallel page-read pass over the caller's
existing `max_results`; `scan` is the zero-page-read mode and no new depth
budget was added. `evidence.rs` unit tests check exact offsets, gaps, CJK
offsets, independent-host corroboration and year conflicts; core-rs tests cover
standard, deep and scan against a local fixture, plus the managed-host
structured-result path. No live comparison is claimed by these tests. The
existing paired holdout remains the discovery measure; an answer-level
comparison must additionally grade the exact passages in the delivered dossier.

## Section-map page reads (2026-12-06)

**Problem:** a long page returned 18-20k characters even when only one section
answered the question, and the model had to scan the whole dump or ask again.

**Decision:** `web_fetch` accepts `outline: true` for a numbered section map
(`index`, heading, character count, short preview) and `sections: [n, ...]` to
return only those sections. Sections come from the extracted Markdown headings;
the preamble is section 1 and a page with no headings is one `Document`
section. Section text is returned verbatim from the extracted source, not
regenerated, and shares the existing `max_chars` bound. The outline is a reading
map, not a claim that the section contains the answer.

**Alternatives rejected:** sending the full text and asking the model to find
the section; splitting on fixed character counts, which cuts headings and
tables; generating section summaries, which would invent a second evidence
owner. The operation adds no network request, model call or persistent state.

## Compounding archive, archival fallback and official-source routing (2026-12-05)

**Problem:** every research question started from an empty cache. A page read
for one question was downloaded again for the next; a blocked official source
was simply unavailable; and a named entity's own website often ranked below
aggregators even though the answer lived on the publisher's page. These are
separate losses of cost, acquisition and depth.

**Decision: owner-scoped evidence archive.** Successful candidate reads are
written through `packages/tofu-core-rs/src/engine/tools/web_archive.rs` under
`<data-root>/cache/search-evidence/<owner>/`. Each entry keeps the canonical URL,
final URL, title, published date, extraction time, ETag/Last-Modified, extracted
text hash and term counts. Reads use `If-None-Match`/`If-Modified-Since`; a
`304` reuses the stored body, and a network failure or unreadable source can
fall back to the stored body with an explicit `Source: cache (...)` label. A
new query first searches the owner's archive with local BM25 over stored term
counts and adds prior evidence to the dossier; bodies are loaded only for the
selected matches. The archive is reconstructible cache data, not a second
durable user-state authority; it is owner-scoped and never returned across
owners. Its evict-only retention budget is 512 MiB per owner: oldest entries
are removed first, so the cache cannot grow without bound and losing an entry
only means the page will be fetched again.

**Decision: acquisition fallbacks.** When the public HTTP reader gets a block,
login wall, JavaScript shell or timeout, the same owner tries the paired
browser extension (`BrowserPageReader`) and then the keyless Internet Archive
availability endpoint. The browser owns read grants, tab cleanup and redaction;
the archive snapshot is labeled `Source: Internet Archive` with its timestamp.
Both `web_search` candidate reads and a direct `web_fetch` use this order.
A typed `Refused` URL (SSRF/blocklist) never enters either fallback. A source
that remains unreadable can still use the stored archive body, clearly labeled
as stale cache.

**Decision: official-source routing in deep mode.** Deep search resolves the
query's likely named entity through Wikidata (`wbsearchentities` then
`Special:EntityData`), requires the returned label to overlap the candidate, and
reads only that entity's declared official website (`P856`). It discovers one
relevant page from the site's `llms.txt`, then `sitemap.xml`, then the strongest
query-relevant outbound link from the site root, and labels the evidence
`Source: official site (Wikidata Q...)`. This route is deep-only so routine
standard searches do not pay its extra requests or latency. A Wikidata claim is
a routing hint, never a factual verdict; the dossier still requires a passage
that supports a query facet.

Unverified search rows are discovery hints, not discarded rows: when the
established list is shorter than the caller's existing result allowance, the
resident tool reads those candidates too and labels their evidence `Source:
search candidate`. Explicit dates become their own facets, and query locators
keep related text together: a version/section heading such as `2.5.8` retains
its whole section, an `Article 50` / `Artículo 14` label opens a plain-text
section on a page whose title or URL matches the document identifier, and a
heading whose normalized text is contained in the query is read as a section.
This is what keeps a definition and its exception, or an article and its
application dates, in the same dossier. When the closest Wayback capture is a
202 anti-bot page, a CDX query filtered to `statuscode:200` supplies a readable
snapshot instead. See the model-free [live depth cases](../../../packages/tofu-core-rs/tests/live_search_cases.rs)
for one recorded run and its failures.

**Alternatives rejected:** a global cross-owner page cache would leak private
sources and create an unbounded shared state authority. Re-downloading every
page preserves freshness but spends the same bytes and turns forever. Using the
search-provider transport for candidate pages violates the network split in
`docs/NETWORK.md`. A model-generated summary of a blocked page invents a second
evidence owner. Treating Wikidata P856 as the answer would confuse an official
URL with a supported fact. A fixed cache TTL or top-k fallback count would add
tuning knobs; revalidation is driven by the origin's validators and the archive
search is bounded by the caller's existing result count.

**Limits:** the archive is a cache, not a trained semantic index; BM25 can miss
a paraphrase. A stale cache body is still stale even when labeled. Browser
fallback depends on a connected, authorized extension and may be refused by the
same read grants. Internet Archive may lack the page, return a blocked snapshot
or a non-200 capture. Wikidata may be ambiguous or lack P856, and `llms.txt` /
sitemaps may be absent; the route then falls back to the site root or skips.
Archive and official-source reads remain subject to the existing body, output,
cancellation and SSRF bounds. No live availability or answer-quality claim is
made here. Tests cover archive round-trip, owner isolation, BM25 selection,
conditional revalidation, stale-cache fallback, offline archive answers,
Wayback recovery, paired-browser recovery, Wikidata/official-site routing and
the existing standard/deep/scan paths.
