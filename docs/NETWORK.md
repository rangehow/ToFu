# Outbound network authority

Tofu-owned outbound requests enter the shared network policy automatically.
Application code uses `packages/tofu-front-rs/host/src/routes/http_client.rs`; libraries that need a
session use the managed client factories in `packages/tofu-front-rs/host/src/routes/http_client.rs`. Provider
selection, credentials, message retries and business authorization remain with
their domain owners.

## Routing and delivery

packages/tofu-core-utils/src/network_auth owns configured proxies, bypass rules and eligible route
construction. `packages/tofu-core-utils/src/network_auth.rs` owns reachability, concurrent probe sharing,
preferred routes and recovery. Health belongs to an origin (scheme, host,
effective port) and one concrete route, never to every destination behind a
proxy. An enabled global proxy serves any external origin. Subscription scope
is an explicit request policy and includes subscription plus global entries;
new subscription integrations do not need a new routing implementation.
Existing provider host recognition supplies the default for legacy callers.
Desktop delegation keeps its independent owner/host authorization boundary.

Loopback, registered direct hosts and configured/environment bypasses remain
direct. An explicit per-request proxy pins that request's route. Probe traffic
is the lower transport boundary: it never recursively requests route admission,
forwards application credentials or invokes an arbitrary business POST.
Generic HTTP probes use HEAD on the credential-free origin; the documented
subscription health probe retains its provider-specific policy.

Native model calls and token refreshes explicitly request `subscription`
scope. Previously a fast direct probe could win even when an operator supplied
a proxy, sending a model POST over a different egress path. After bypass
checks, an eligible pool, Settings or environment proxy excludes direct
access for this scope, including from a warm cache. If all such routes fail,
admission fails. With no configured proxy, direct remains available. Adding
provider names to the legacy host list would still leave direct in the race.
Generic requests keep their adaptive routing.

Cold routes share a concurrent probe race and return the first usable path.
Healthy cached routes return immediately while due alternatives recover.
Configuration changes invalidate measurements; unchanged settings preserve
them. Probe results that started before a real request or topology change
cannot overwrite fresher evidence.

Requests and synchronous/asynchronous HTTPX (including MCP httpx2) route at their adapter/transport boundary, after request
preparation and before response-body consumption. This preserves multipart
bodies, redirects, streaming and client hooks. Only proven connection-setup
failures advance to another eligible route. Response status, response read
timeout, write failure and ambiguous disconnect never replay the request.
Each route is attempted once in that request's route plan; existing domain
retry contracts remain outside this layer.

The front host's curl-based HTTPS adapter passes request headers through a
private file for both buffered and streaming requests. On Linux the file is
anonymous and memory-backed. Curl receives a reference to that file, while
the payload continues through standard input. The adapter disables curl's
automatic user configuration load so local curl settings cannot enable
credential-bearing traces or change redirect behavior.
Cancellable provider POSTs use the same Hyper and curl routes. For HTTPS
the adapter retains the curl child through cancellation and waits for it
to exit before returning a local Stop acknowledgement.

The Rust route specification owner is
`tofu_core_lib::network_auth::route_specs`. It reads the Settings-owned
`server_config.json`, takes a process environment snapshot and the registered
direct hosts, and resolves eligible proxy credentials through the vault port.
An explicit request proxy pins the route. Otherwise local hosts and configured
bypasses go direct, and the origin's allowed proxy pool and environment routes
feed the shared health ranker. A missing or unreadable settings file fails the
policy read. `tofu_core_lib::network_auth::route_health` owns the native
probe claims, healthy route ranking, backoff, and per-origin observations.
A cold managed plan yields probe work and no attemptable candidate until a
route responds. A superseded probe cannot replace a newer request result or
survive a topology change. When admission has no candidate, the callback
returns a typed `RouteUnavailableReason`: `NotConfigured` when no route is
configured or the settings policy is unavailable, and `AllUnhealthy` when
configured candidates are all unhealthy or quota-exhausted. Policy failures
remain distinct typed `Policy` errors. The engine maps these pre-dispatch
failures to a typed retryable `RouteUnavailable` transport/provider outcome,
never an ambiguous post-write transport failure, within the route layer itself.
The provider retry owner never reissues a complete model request after a lost
response head: a request that finished writing (or sent its full body) and then
lost the connection before any response head is
`TransportFailure::DeliveryUnknown`, which the delivery policy below settles
terminally. Only a provably `TransportFailure::NotDelivered` failure is
eligible for replay under that policy.
Outbound HTTPS/ALPN HTTP/2 connections in
`packages/tofu-core-rs/src/engine/provider_wire/h2_and_transport.rs` enable OS
TCP keepalive (`SO_KEEPALIVE`) and drive RFC 9113 `PING`/`PONG` keepalive on
the shared `tofu-front-rs` liveness contract (30s interval / 20s PONG timeout)
so long-reasoning streams (120s+ TTFT) do not suffer silent proxy/edge idle
disconnects while half-open connections are evicted promptly. When a pooled
HTTP/2 connection drops after request-body upload across N multiplexed streams,
the pool deduplicates reporting per `conn_id` (`drop_reported: AtomicBool`) and
reports `failure: "midstream"` (`RouteFailure::Midstream`) so a single upstream
idle EOF triggers background re-probing without tripping global `AllUnhealthy`
backoff for sibling streams or unrelated origins.
`tofu_core_lib::network_auth::route_service`
composes these owners for authenticated host callbacks `network.route_candidates` and
`network.report`. It races probes through an injected transport and binds a
report to the admitted origin, route and one-use ticket.
`tofu_mcp::network::native::NativeNetworkBinding` supplies the Rust reqwest
probe transport and read-only proxy vault when built with `native-network`.
Probe I/O runs as a task on the binding owner's runtime. Runtime shutdown
cancels that task and releases the probe worker waiting for its outcome.
For proxied origins, local TCP to the proxy is instant while upstream
`CONNECT`/SOCKS5 tunnel setup, remote DNS/TCP, and end-to-end TLS handshake
span both `reqwest`'s `connect_timeout` and `read_timeout`, so proxied probes
apply the shared total probe budget (`connect_timeout + read_timeout`) across
those sub-phases while direct probes keep `(connect_timeout, read_timeout)` and
`.timeout(connect_timeout + read_timeout)` preserves the existing total probe
ceiling.
A Rust host can initialize it with `NativeNetworkBinding::for_process` using its
authenticated owner, Settings directory and runtime. The binding captures the
process proxy environment and creates its own report authentication key.
The exact request client requires an admitted route, validates the requested
URL against the route query, and returns redirects to its caller. The
resident execution host passes its authenticated storage owner and settings
directory when launching `tofu-mcp-host`. The child installs the native
binding for outbound callbacks, rejects a different owner on its private
control pipe, and continues to forward unrelated callbacks over that pipe.
Trading catalogue and provider-history requests use the authenticated
owner’s exact resource network client. The API accepts search terms, markets,
security codes and dates. The market adapter owns the fixed Eastmoney origins,
read-only request format and source-page validation.
The admin OAuth reachability check uses the same authenticated owner route
authority with subscription scope. Its four fixed OAuth targets carry no
credentials, preserve redirect status for region-block detection, and use
the existing eight-second request timeout and 64 KiB response-body limit.
The proxy connectivity diagnostic (`POST /api/v4/network/proxy-test`) requires
the `admin` scope (both in `tofu-api-contracts` and defensively inside
`packages/tofu-front-rs/host/src/routes/server_config.rs`), never accepts a
caller-supplied target URL, and probes only one of three fixed public HTTPS
targets selected by `scope` (`subscription` -> `https://api.openai.com/`,
`global` -> `https://connectivitycheck.gstatic.com/generate_204`, `search` ->
`https://www.bing.com/robots.txt`) with redirects and retries disabled. Proxy
URLs are restricted to `http`, `https`, `socks5` (upgraded to `socks5h` so DNS
resolves at the proxy), and `socks5h`, with no path/query/fragment and a
non-zero port. Loopback proxies (`localhost`, `*.localhost`, `127.0.0.0/8`,
`::1`, such as a local `mihomo` listener on `127.0.0.1:17890`) are permitted
only for a host-level personal administrator (`tenant_id` absent) in `open` or
`private` mode; all other non-public addresses (RFC 1918, link-local / cloud
metadata `169.254.0.0/16` / `fe80::/10`, unspecified, CGNAT, ULA, multicast,
broadcast) and `.local` / `.internal` / `.home.arpa` suffixes are rejected with
HTTP 400 (`proxy_host_blocked`), and public proxy hostnames are resolved and
pinned before connecting. Embedded proxy credentials are stripped from the
echoed `proxy` field, and probe failures emit closed `error_code` values and
static messages instead of raw transport error strings.

The resident replies to unbound network callbacks from older binaries with
a handled error so they cannot silently fall back to direct egress.
The same child uses the exact transport for the owner's GitHub outbox.
Resident `web_search` also sends the common `tofu-search` provider requests
through the owner-bound child's exact client when no explicit search endpoint
was selected. Every query uses the current Settings search blocklist.
The standalone API composes the same child for each authenticated owner.
Managed search requests retain their URL and reject cross-origin redirects.
An operator-configured SearXNG origin can be on a private address. Search tool
arguments select the query and leave the service origin with the operator.
Candidate-page reading uses the separate public or paired-browser read tool.
When the public reader cannot extract a source, the same owner may retry it
through the paired browser extension and then a public Internet Archive
snapshot; a typed `Refused` destination never enters either fallback. These
fallbacks keep the same owner, read grants and cancellation boundary.
On Linux Home, the native public page reader can use the Resource Fabric
route authority after a DNS or TCP failure. It dispatches a credential-free
GET to a connected provider with a bidirectionally authorized page or site
scope. Site scope binds the scheme, host, and port. Each redirect re-enters
destination admission. An explicit DNS or TCP connection failure from the
serving node admits another authorized provider. Home rechecks live grants
and paired identity between attempts. An HTTP response or streamed bytes
settle placement. The provider uses its existing outbound proxy policy.
Paired-node clients can also borrow an explicitly shared route from their
Home after a DNS or TCP failure.
The node operator can delegate public web reads to a specific saved pairing.
An exact public page or site review can cover current and future delegating
providers. The node uses its ordinary outbound route on the first read.
Fixed-provider reviews probe the exact target during confirmation. Reads
check the current delegation and the Home grant on every request.
The default `tofu node fetch` streams the full public response to stdout.
Home uses the same placement and authorization check for previews and
streams. The paired data plane carries transfer bytes and the desktop
command returns a completion receipt. Older providers and JSON clients
use the bounded response. The native `download_file` tool uses the same
authorized shared stream on a DNS or TCP failure and stages the complete
response before publishing to the requested workspace.
A reviewed `tofu://service/<id>` address selects an exact HTTP endpoint on a
paired provider, including private addresses declared locally on that node.
Named reads use the same paired transfer and pre-response connection
failover, restrict the request to GET without caller credentials, and leave
redirects unfollowed. Before streaming a new named HTTP service, Home can
offer an endpoint-pinned review for the requested logical address. Named HTTP
reads check the current grant without using public archive recovery.
For public and named reads, Home also selects another
currently authorized provider after withdrawing a command that no node
claimed. The desktop queue uses the existing node liveness and command
deadlines to verify the withdrawal. No extra probe or durable state is
required.
See [public webpage reads](modules/resource_fabric.md#shared-public-webpage-reads)
and [named HTTP services](modules/resource_fabric.md#named-http-services).
Explicitly declared TCP destinations use the provider's native TCP route.
The paired byte plane offers two credential-bound directions per paired
participant. An approved command on Home or on a paired workspace node
uses a command-lifetime loopback listener. Placement follows the stable
service address and checks the current execution node's approved audience,
including after workspace migration. See
[named TCP services](modules/resource_fabric.md#named-tcp-services).
The opt-in `provider-streaming` adapter exposes the same exact client through
the Rust provider streaming port. A blocking provider worker receives headers
and reads SSE incrementally from the owning async runtime. Cancellation drops
the outstanding network operation, and the provider retry layer preserves the
outcome of a delivered HTTP error without reopening the POST. Proxy credentials
come from route admission. The adapter is ready for individual provider owners
to compose, including operations with their own billing settlement.
The resident `tofu-engine` (`packages/tofu-core-rs/src/engine/serve.rs`) also attaches `OutboundRouteService` directly to `HttpStreamingTransport` and `RoutedOAuthRefreshTransport` when no explicit `--proxy-url` override is supplied, supporting authenticated HTTP `CONNECT` and `SOCKS5h` proxies while keeping loopback and `NO_PROXY` / `proxy_bypass_domains` destinations direct and only failing over on pre-write connection-setup failures.

Model calls made inside the server used to share a direct client across owners.
The server now binds each connection pool to its owner and policy directory.
Normal rounds and lazy compaction in one factory share that pool. Compaction
OAuth refresh also uses the same routing service. The resident engine and
the live Paper Studio test construct the same binding with `OwnerProviderNetwork`.
The server's headless text path (including the paper pipeline) and manual
compaction also request subscription routing on the native HTTP client.
Configured embeddings and standalone turns bind their actual owner and
policy directory. A zero owner previously disabled embedding admission.
For standalone requests without a settings root, the shared environment
resolver applies per-destination proxy and bypass rules.
The engine reports the signed route, route ID and original URL together so
the authority can validate each observation. Proxy authentication failures
count against the route. HTTP/1.1 and HTTP/2 pools include the proxy scheme
and credentials in their hashed identity.

An HTTP/1.1 peer can close an idle connection after a complete response.
Before writing the next POST, the engine checks the pooled TCP or TLS stream
with a nonblocking read. It reuses the stream only on `WouldBlock`. On EOF,
other errors or unsolicited bytes, it discards the stream and obtains another
connection on the same admitted route.

An HTTP/2 peer can finalize its response before consuming the full request
body, for example an early 413 or 429 while a large upload is still streaming.
The engine polls the response head while sending request-body capacity waits,
so that received HTTP response wins over the peer's required
`RST_STREAM(NO_ERROR)` for the unfinished upload. The response enters normal
provider policy without replaying the POST.

A request can finish writing (HTTP/1.1) or send its full body (HTTP/2) and
still lose the connection before any response head arrives. Delivery is then
`TransportFailure::DeliveryUnknown`: the upstream may have accepted and billed
the request, so neither the transport nor the resilient provider reissues it.
The lost pooled connection is evicted, the provider result carries the
`provider_delivery_unknown` structured detail marker, and session/fallback
policy settles it as a terminal `delivery_unknown` failure (`Dropped`, never
`Resend`, `RetryTurn`, or `RetryOnFallback`). Only a provably
`TransportFailure::NotDelivered` failure (no request byte reached the
provider, the request body/END_STREAM was not completed, or HTTP/2 remote
`GOAWAY` / `RST_STREAM(REFUSED_STREAM)` proved per RFC 9113 §6.8/§8.1.4 that
no application processing occurred) is eligible for pre-head replay. Once a
response status/headers arrive, delivery is known rather than
`delivery_unknown`: non-200 error responses keep the provider's HTTP status
policy even if the error body truncates; an HTTP 200 stream whose completion
frame already arrived finishes cleanly even if trailing socket teardown drops;
and an incomplete HTTP 200 stream aborted mid-flight (such as HTTP/2
`RST_STREAM(INTERNAL_ERROR)` or TLS/TCP reset) classifies as
`TransportFailure::StreamAborted` (never `provider_delivery_unknown`).
Non-metered `StreamAborted` drops with zero emitted output retry/fail over
within the provider's bounded budget, while streams that already emitted
partial output are never replayed by the provider and enter `Session`'s
continuation-prefix / `premature_close` recovery. Connection-setup failures
remain eligible for failover. An HTTP 403 carrying the structured provider code
`RegionError` ends the current dispatch before credential rotation or
connection recovery. An ordinary account-level rejection retains its existing
failover behavior.

Machine-egress listener registration remains a separate lifecycle operation.
The callback and transport tests use only loopback TCP.
Run the Rust test suite with
`cargo test --locked --offline -p tofu-core-utils`.

Problem: only known subscription endpoints received route selection and
connection failover, while generic and async requests could repeatedly select
an unavailable proxy. Decision: common route admission at the HTTP transport
boundary, with request-scoped policy and typed failures. Alternatives rejected:
per-channel retries; changing timeout numbers; probing with business requests;
global monkeypatching of requests/httpx; treating every timeout as replay-safe.

## Upstream proxy node rotation

A configured proxy can be healthy while the node it selected is not.
`packages/tofu-front-rs/host/src/routes/http_client.rs` is an action on the proxy layer, not
another route selector: it repairs the node *behind* the configured proxy, so
every existing route heals without a per-destination decision.

It discovers the running local mihomo (process arguments plus the read-only
`external-controller`/`secret` fields), probes every leaf member of the
Selector that the target's rule uses through `GET /proxies/{name}/delay` (a
real HTTP request through that node, not a TCP ping), selects the first node
whose probe passed, verifies the target once through the same shared route
construction (`lib.proxy.network_route_specs` +
`lib.network_routes.probe_route`), and rolls back before trying the next
probed candidate when that verification fails. The current selection is probed
first, so a working node is never moved. Only runtime selection changes go
through the controller; the mihomo configuration file is never modified, and
the controller is restricted to loopback so a secret cannot be sent elsewhere.
Dry-run is the default (`--apply` changes a selection), and every run writes a
`proxy_node_rotation` audit record with the current-node verdict, each
candidate's probe result, the chosen node, the end-to-end result and rollback
state. All candidates failing returns a report naming each one and its
failure; a successful switch is not escalated.

Problem: the shared route layer could only choose among configured proxy
routes, so a dead upstream node made every request on that route fail —
`chatgpt.com` failed with `SSL_ERROR_SYSCALL` while another destination worked
through the same local proxy. Decision: repair the upstream node at the proxy
layer, using the provider's runtime API, and keep route admission unchanged.
Alternatives rejected: a second domain-local route selector; replaying the
business request against each node; writing `config.yaml`; treating a TCP
connect as proof that a node works; switching to a node whose probe failed.

Proxy rotation logic (probing candidate nodes, applying the first passing node, and verifying end-to-end) is owned by `packages/tofu-core-utils/src/network_auth/proxy_control.rs`:

```sh
# Verify proxy-control probe, selection, apply, and rollback logic:
cargo test --locked --offline -p tofu-core-utils proxy_control
```

The delay endpoint's `timeout` field is the provider's probe budget (named
`MIHOMO_DELAY_TIMEOUT_MS`, not a product knob); the controller client's read
bound is derived from it. Verification:
the owning crate's test suite covers probe, choice, apply,
post-switch verification, rollback, all-candidates-failed, dry-run, rule-based
group discovery, loopback/secret constraints, and a real loopback HTTP
controller exercising the actual PUT/DELAY client.

## Machine proxy integration (mihomo/Clash)

A healthy proxy process can still be an unusable egress for one destination:
the local rule sends it `DIRECT` while the machine's direct path is down, or
the rule selects a group whose node is dead. The shared route layer sees one
`environment proxy` route and cannot see the decision inside the proxy.

`packages/tofu-front-rs/host/src/routes/http_client.rs` explains and repairs that layer without
writing the proxy configuration file:

- **Explain.** It discovers the loopback mihomo controller, matches the target's
  host against `GET /rules` (simple domain rule types; an opaque earlier rule
  marks the decision uncertain), resolves the rule target through
  `GET /proxies`, probes the direct path with the shared `probe_route`, and
  probes the rule's proxy/group and the final `Match` group through
  `GET /proxies/{name}/delay`. The report names the rule (index, type,
  payload, target), each probed layer, and a verdict such as
  `rule_direct_dead`.
- **Repair.** A dead `Selector` is reported for the existing `proxy_rotation`
  assessment; this adapter never moves a selector automatically (apply there
  still requires a controller-bound verifier). When the direct path is dead
  but the final `Match` group reaches the target, Tofu provisions one loopback listener
  (`tofu-egress`, `127.0.0.1:17895`, `proxy: <Match group>`) by sending a full
  runtime config to `PUT /configs` with `payload` built from the same file.
  The file is only read; the listener lives in the running process, inherits
  the proxy's `authentication`, and disappears when the proxy restarts.
  Selector selections are snapshotted and restored around the reload.
- **Route.** `lib.proxy.network_route_specs` appends the verified listener as
  an ordinary proxy route after the environment proxy, carrying the proxy's
  credentials only inside the route's `proxy_url` (omitted from repr, logs and
  audit). The existing `RouteManager` health and connect-only failover decide
  when it is used; there is no per-domain branch in a transport.
- **Trigger.** `send_routed_request` and `websocket.connect_routed` schedule
  one coalesced background repair per origin when every route failed before
  delivery. The failed request stays failed; the next request or the channel
  supervisor's next tick uses the repaired plan. Business requests are never
  replayed.
- **WebSockets.** `packages/tofu-front-rs/host/src/routes/http_client.rs` gives `wss` transports the
  same plan: one attempt per route, `proxy=` only for proxy routes, and health
  reported through the shared manager. `probe_route` maps `ws`/`wss` to
  `http`/`https`, so a WebSocket origin is probed over its TLS origin.

Problem (2026-11-28): 企业微信 and 微信 bot sessions failed with
`SSLEOFError`/`NetworkRoutesExhausted`. The local mihomo rule
`DOMAIN-SUFFIX,qq.com,DIRECT` matched `openws.work.weixin.qq.com` and
`ilinkai.weixin.qq.com`; the direct path timed out while the default group
reached both. Decision: explain and repair the proxy layer through its runtime
API, with a scoped listener instead of rewriting the user's rules. Alternatives
rejected: writing `config.yaml` or a rule override (global to every application
and fights subscription-managed rules); switching mihomo to global mode
(affects unrelated traffic); a second route selector; replaying the failed
request; a second mihomo process (duplicate providers and credentials).

Problem (2026-12-01): `MihomoController._request` capped all controller
responses at 1 MiB (`_MAX_RESPONSE_BYTES`), silently truncating live `/rules`
tables (~9,800 rules / ~2.37 MiB) into invalid JSON and breaking every
`MachineEgress` auto-repair attempt (`GET /rules returned non-JSON`). Decision:
raise the `/rules` response bound to 16 MiB (`_MAX_RULES_RESPONSE_BYTES`) and
read `max_bytes + 1` bytes so an oversized response raises an explicit
`MihomoError` instead of silent JSON truncation. Alternatives rejected:
streaming partial JSON (loses late `Match` rules) or removing the cap entirely
(unbounded memory on a misbehaving loopback service).

Problem (2026-12-15): Automatic background hooks (`tofu-mcp` route exhaustion,
`tofu-engine` exhaustion/geo-block hooks, and `channels/egress.rs`) called
`mihomo_healer::heal_origin(..., |_| true)` directly, which (a) silently mutated
the host-wide Mihomo `Selector` behind the user's back on transient failures,
(b) truncated candidate probing to the first 12 list entries without excluding
download-only/free/low-multiplier/subscription-info nodes (rotating the whole
host onto broken `下载专用 | x0.01` nodes), (c) skipped probing the current node
first, and (d) sent repeated `PUT /configs?force=true` full reloads every 60s
when `openws.work.weixin.qq.com` hit a `DIRECT` timeout even while
`tofu-egress` (`127.0.0.1:17895`) was already listening. Decision: enforce
`SelectorMutationPolicy::ReadOnlySelector` across all automatic background
hooks (`heal_discovered_controller_for_url`,
`heal_geo_blocked_controller_for_url`, and `channels/egress.rs`), make
`tofu-egress` injection idempotent by checking whether the loopback listener is
already active before calling `PUT /configs?force=true`, and harden explicit
controller-bound rotation (`heal_origin` / `heal_geo_blocked_origin`) to probe
the current node first, filter unsuitable download/free/low-multiplier/info
node labels, and concurrently probe all eligible candidates without an
arbitrary prefix cap. Alternatives rejected: throttling selector mutation with
a cooldown knob (still hijacks the host proxy and violates Principle 5);
hardcoding vendor-specific node allowlists (fragile across subscriptions).

Verification: the owning crate's test suite (rule/group explanation,
runtime-payload provisioning, file immutability, selection restore, opaque-rule
safety, exhaustion coalescing, route-plan membership),
the owning crate's test suite (including >1 MiB `/rules` tables and
explicit overflow refusal), and the owning crate's test suite
(connect-only failover, non-replay of a server refusal, explicit proxy, `wss`
probe mapping).

## Provider pacing

A provider that limits requests per window states the limit only in its
responses. `packages/tofu-front-rs/host/src/routes/http_client.rs` turns those signals into
first-in, first-out send admission for one quota lane: an opaque, non-secret
identity the request owner names (model dispatch uses `Slot.quota_lane()`:
routed provider, credential ID, wire model) with the window the provider counts
that quota over (dispatch: `quota_watch.WINDOW_S`, the gateway's minute; a
`RateLimit-Policy` window replaces it). The provider's window is the only time
constant; nothing is configured.

- **Signals.** A refusal naming a request limit over the window (the gateway
  body `App:**NNNN在模型:M每分钟请求次数超过限制`) teaches the limit: how many of
  the lane's requests were written within the window before the refused one.
  `Retry-After` (RFC 9110) and an exhausted request window of the
  `x-ratelimit-*-requests`, `anthropic-ratelimit-requests-*` or `RateLimit-*`
  headers hold the whole lane until the named instant; a limit those headers
  state replaces a learned one. The LLM transports attach a refused response's
  parsed headers to its `RateLimitError` (`attach_provider_rate_signals`);
  bodies stay with their domain classifier.
- **Admission.** A lane is unpaced until it has a limit. A paced lane admits a
  request while fewer than the limit occupy the trailing window, otherwise at
  the instant the oldest leaves it. Grants follow the order each request
  first joined: one that comes back (refused, or moved to another lane)
  passes its first ticket's order and keeps its turn, so none starves. A
  request occupies the window from when the managed transport writes it
  (`note_wire_send` in `send_routed_request` and `RoutingAsyncTransport`), not
  from its grant: preparing a large body takes long enough that an older
  request can reach the provider after a newer one is granted. It occupies
  one window plus the round trip of the lane's latest refusal, which bounds
  how late after the write the provider's limit check can count it; refusals
  at the window's edge would otherwise teach a limit one too low.
- **Learned limits stay current.** A learned limit may describe a moment when
  another workload shared the quota. While requests wait behind it, one
  request per provider window goes beyond it: served, the limit retires (the
  provider took more); refused, it is learned again. A declared limit needs no
  probe.
- **Ownership.** The pacer never sends, retries, selects a route or reads a
  body. Its owner waits out `PacingTicket.poll()` delays with its own
  abortable, metered wait, binds the transport call with `paced_send`, and
  reports the provider's refusal or answer. Model dispatch paces after the
  shared-contention gate and before transport
  (`packages/tofu-model-routing/`); immediate-only callers yield with
  the lane's delay instead of waiting.
- **Choosing a lane.** `ProviderPacer.admission_delay` says how long a request
  would wait on a lane, without joining it. Model dispatch prefers, among the
  eligible slots, the ones whose request could be sent soonest (pacing delay
  and the gate's probe delay), so automatic work spreads over the keys
  configured for a Model; a warm conversation keeps its key until that key's
  queue is a full provider window deep (`LLMDispatcher._select`), because a
  move pays a cold prefill.
- **What a lane counts.** Every request this process sends through model
  dispatch on that credential and wire model: conversation rounds, auxiliary
  calls and request-scoped route groups alike. Another process on the same
  key (Tofu's API host or execution host, an evaluation relay) is visible only
  through the provider: a refusal teaches this process its share of the
  window, and the capacity probe retires that share when the other workload
  leaves.
- **Retention.** State is per process and in memory. A lane with waiting or
  in-window requests is never evicted; idle lanes keep their learned limit
  under the route-health retention bound (64 idle lanes, 24-hour expiry).

Problem (2026-11-13): Tofu's own bursts of 10-17 kimi-k3.1-pro requests a
minute on AppId …5409 were sent until the gateway refused them (six Watchdog
quota episodes 04:54-05:51; about ten conversation rounds accepted per
minute). The shared-contention gate then held the rest behind 0.3→15 s probes,
each one refused until the window freed (holds up to 35.8 s), and released
every waiter at once on a success. Nothing paced a send before a refusal, and
429 headers were dropped before classification. Decision: pace each quota lane
from the provider's own signals at this authority, first in, first out, with
the occupancy measured from the actual write. Alternatives rejected: a
configured requests-per-minute per key (a setting that ages; gateway limits
change per AppId and model); shorter gate probe spacing (still sends into a
full window and keeps the herd release); moving every paced request to the
freest key at once (a warm conversation's cold prefill can cost more time than
its queue; the owner lifted the cost constraint on 2026-11-13, not the time);
pacing inside one domain such as translation (another domain-local selector);
and measuring occupancy from the grant (refused at window boundaries in the
loopback spec when an older, larger request reached the provider later).

## Verification

The executable contract is the owning crate's test suite, plus route,
proxy, HTTP-client, subscription-stream and channel suites. Fault injection
covers unavailable routes, one delivered body, multipart preparation, ambiguous
delivery, bypass rules, origin isolation and both async response modes.
the owning crate's test suite also exercises the actual
search host transport with a controlled loopback origin and proxy: origin
isolation, route and engine recovery, concurrent probe sharing, partial search
results, and source-ban admission. It does not measure Internet availability.
Provider pacing is specified by the owning crate's test suite (fake
clock), the owning crate's test suite (dispatch
admission and lane choice) and
the owning crate's test suite: a loopback provider
enforcing a per-minute limit per key, driven through real dispatch and both
managed transports on a scaled clock.


## Integration and lifecycle

OAuth helpers in `packages/tofu-oauth/` and model request preparation carry explicit
subscription scope, including future provider hosts. The public
`lib.http_transport` facade serves optional plugins. The search package exposes prepared-Requests, HTTPX-client and
anonymous-browser proxy ports; its host binding uses this same authority,
without an independent HTTP failover chain.
Browser contexts select their initial destination's route; their subresources
and redirects retain the browser's context-wide proxy semantics. Command
transport probes reuse the route specifications with their credential policy.
Standalone SDKs and pre-dependency bootstrap retain their own transport lifetime;
they must receive policy through their explicit environment/client composition
ports, rather than importing a running application's mutable state.
The Rust MCP client (`packages/tofu-mcp/src/network.rs`) is such a port: for
each HTTP request it asks its Python binding for
`network_route_candidates` and reports every attempt to
`report_network_route`, with the same connect-only failover and no replay of
a delivered request; without a binding it connects direct.
A long-lived SDK session that Tofu restarts (the Feishu bot) is admitted on
the route it actually takes before each session, waits that route's
`RouteManager.circuit_delay` (policy circuits included) when not admitted, and
reports each session end as a failed request and its first delivered event as
a successful one, so restarts follow the shared circuit schedule
([integrations_api.md](modules/integrations_api.md#feishu-reconnection)).
A library that would fetch an asset on first use does not run on a request
path: tokenizer vocabularies ship with the install, so token counting opens no
connection ([context engineering](modules/context_engineering.md)).

### Interpreting search and route health

Search engine health and outbound route health are separate, process-local
observations. `tofu_search.search._common` owns the per-engine breaker; its
orchestrator can also report an unfinished recovery probe as `circuit_open`
even while that probe is still running. The fetch package owns a separate
per-domain breaker. Neither label identifies a shared route failure by itself.
The host's `lib.network_routes.RouteManager` scores each origin and concrete
route: a generic HTTP response proves route reachability, while its status or
content can still be rejected by the engine. A failed origin does not open
another origin's route circuit even when both use the same configured proxy.
An actual shared proxy or egress failure can nevertheless affect several
origins independently and needs independent route or transport evidence.

Route probes reopen an eligible path; a successful real request clears its
connection backoff debt. Route status is in-memory and belongs to the process
that made the request. The status projection does not expose a last-success
time, and a successful reachability probe is not proof that a search engine
returned usable results. A new process or a different host's status cannot
reconstruct the execution process's earlier breaker state.

Connection pools retain idle connections without limiting active requests.
Configuration generations retire idle proxy pools; active response streams
release theirs after closure. Async cancellation joins route-wait and cleanup
ownership. A cancelled synchronous model attempt cannot send after route probing.

**Owner interruption.** A synchronous owner that must stop a request in
flight binds a `RequestInterruption` around it
(`outbound.network_interruption`, `packages/tofu-front-rs/host/src/routes/http_client.rs`).
Every managed connection the binding thread's requests use, new or pooled,
joins the handle; `interrupt()` is final and shuts those sockets down, so
connection setup or a response wait (a long poll the server holds) fails at
once, and a later request under the handle is refused before route selection,
like `network_cancellation`. The owner's interruption never counts against a
route's health. Requests outside the binding, including the same thread's
later ones on a pooled connection, are untouched. *Problem (2026-11-10):* the
微信 channel's `close()` could only set a flag while its run thread sat in
iLink's 35 s `getupdates` hold, so each restart outlived the session's stop
contract. *Decision:* interruption at the connection boundary every managed
session already shares. *Alternatives rejected:* closing the session's pool
(urllib3 closes only idle connections), closing the socket (a blocked reader
is not woken on Linux), shortening the hold or the read timeout (tuned knobs
that still ignore the close), and abandoning the request on a helper thread
(the poll stays live after its owner stopped). Interrupting an in-flight send
makes its outcome unknown, so owners bind it around waits, not around sends
whose duplicate they could not reconcile.
HTTPX CONNECT phase is observed through httpcore tracing: its read timeout is
connection setup, while application-header/body read timeouts remain ambiguous.

Health retention reuses the existing netpath cache policy: 64 idle origins,
24-hour expiry, with in-flight probes protected. No request or probe is refused
to fit that cache. The independent netpath background poller is retired; Settings
projects the common route health. A controlled 1,000-origin replay retained
64 origins / 77,888 traced bytes versus 1,000 / 411,898 before the cache bound.
1,000 warm route selections issued zero probes (median 6.187 microseconds on
this host). These measurements cover routing overhead, not Internet latency.

### Shared HTTP retry policy & async job polling (`tofu-core-utils::resilient_http`)

- **Problem**: `packages/tofu-front-rs/host/src/webhooks_engine.rs`,
  `packages/tofu-front-rs/host/src/routes/media_generations.rs`, and
  `packages/tofu-front-rs/host/src/routes/skills/catalog.rs` each maintained
  separate RFC 9110 `Retry-After` header wrappers and ad-hoc backoff helpers.
- **Decision**: Centralize zero-hyperparameter HTTP retry status classification,
  RFC 9110 §10.2.3 `Retry-After` parsing (`parse_retry_after_header`,
  `parse_retry_after_from_map`), shared-ladder backoff (`SHARED_BACKOFF_LADDER_MS`),
  and the runtime-agnostic cancellation-aware async poll driver
  (`poll_external_job_async`, redacting failure details via `tofu-bytes-util`) in
  `packages/tofu-core-utils/src/resilient_http.rs`.
- **Alternatives rejected**: Adding a `tokio`-bound wrapper crate (rejected:
  `tofu-core-utils` remains runtime-agnostic and zero-`Cargo.lock`-churn so sync
  tests and async hosts share the exact same policy).
