"""lib/tools/registry/_spec.py — ToolContext / ToolSpec + the spec registry.

The **single home** of the process-global spec registry:

  * :data:`_TOOL_SPECS` — the ordered list of registered :class:`ToolSpec`
    objects (registration order is prompt-cache-critical).
  * :data:`_REGISTERED_KEYS` — the set of keys already registered (dedup).
  * :data:`_dispatch_registry` — the late-bound dispatch registry the executor
    installs at startup via :func:`sync_spec_handlers`.

These live here and ONLY here. ``_build`` (built-in registration) and
``_plugins`` (entry-point discovery) both append to the SAME :data:`_TOOL_SPECS`
list through :func:`register_tool_spec`, and :func:`all_specs` /
:func:`assemble_tool_list` read it. The package ``__init__`` re-exports the
list/set objects themselves, so tests that mutate ``registry._TOOL_SPECS[:]``
in place touch this single home.

Dependency direction: ``_spec`` depends only on schema/build-neutral helpers;
the built-in builders import it, never the reverse.
"""

from __future__ import annotations

from collections.abc import Callable, Mapping
from dataclasses import dataclass, field
from threading import RLock
from typing import TYPE_CHECKING, Any

from lib.log import get_logger, task_log_tag
from lib.tools import _rust_bridge as _bridge

if TYPE_CHECKING:
    from lib.tools.environment_capabilities import EnvironmentSnapshot

logger = get_logger(__name__)


# A dispatch handler — same signature as lib.protocols.ToolHandler.  Typed
# loosely here to avoid importing the protocol into this low-level module.
ToolHandlerFn = Callable[..., tuple[str, str, bool]]
ModelInputObserver = Callable[[dict[str, Any], Mapping[str, Any]], Callable[[], None] | None]
ToolResultMetaBuilder = Callable[
    [str, dict[str, Any], str],
    dict[str, Any],
]


@dataclass(frozen=True)
class StreamStartPort:
    """How one tool starts while its response still streams, and how it reconciles.

    Declare it (``ToolSpec.stream_start_by_name``) only for a tool that is
    idempotent by a key in its arguments and whose effect is owned by the
    issuing attempt (docs/PROJECT_COORDINATION.md, "A delegation starts when
    its arguments are complete"). ``start(task, name, arguments)`` begins the
    effect the moment the call's arguments are complete and never raises; the
    attempt's ordinary dispatch of the same call adopts it. ``settle(task)``
    withdraws, through the tool's own cancel path, every started effect that
    no dispatched call adopted; it runs after each tool batch and when the
    attempt's model loop ends on any path.

    ``key_argument`` names that key for a write that keeps write reconciliation
    (not in ``idempotent_tools``, so a dispatched Worker's unconfirmed call
    stays fenced) yet is idempotent by the key, as ``send_project_message``.
    """

    start: Callable[[dict, str, dict], None]
    settle: Callable[[dict], None]
    key_argument: str = ''


# ══════════════════════════════════════════════════════════
#  ToolContext — the inputs every gate/build decision needs
# ══════════════════════════════════════════════════════════

@dataclass
class ToolContext:
    """Everything a :class:`ToolSpec` needs to decide whether to contribute.

    Built once per task by :func:`assemble_tool_list` from the resolved
    model config.  Two fields are mutated by the assembler *between*
    phases so capability-phase specs can self-gate:

    - :attr:`current_count` — number of tools accumulated so far (lets a
      base-phase spec like conv-ref require that *some* tool already exists).
    - :attr:`has_base_tools` — set ``True`` once the base phase produced ≥1
      tool; read by capability-phase specs (memory, scheduler).
    """

    cfg: dict[str, Any]
    task_id: str
    project_path: str
    project_enabled: bool
    search_mode: str
    search_enabled: bool
    fetch_enabled: bool
    code_exec_enabled: bool
    browser_enabled: bool
    desktop_enabled: bool
    image_gen_enabled: bool = False
    human_guidance_enabled: bool = False
    scheduler_enabled: bool = False
    # Authenticated owner used by owner-scoped capability discovery. Zero means
    # no durable/browser authority (for static inventory and isolated tests).
    owner_user_id: int = 0
    # ``lean`` is a retained backend seam (chat_mode.is_lean_mode, currently
    # always False after the air/pro tier merge). When True, the always-on
    # capability tools that attach purely on has_base_tools — memory / todo /
    # scheduler — skip themselves, shipping only search+fetch+read+inspect
    # (≈4 tools) instead of ~15. Kept for a future "auto-retract tools on a
    # simple turn" feature. See lib/tasks_pkg/chat_mode.is_lean_mode.
    lean: bool = False
    messages: list[dict[str, Any]] | None = None

    # Conversation id — used to make schema-shaping decisions sticky for a
    # conversation's lifetime (e.g. the multi-root path hint). Empty for
    # one-off / stateless assembly (tests, compat adapters).
    conv_id: str = ''
    # Headless request task whose conversation id is only a job label
    # (lib.tasks_pkg.conversation_delivery): deferred-completion tools are
    # withheld or described as unavailable, and the assembler withholds every
    # ``ToolSpec.saved_conversation_tools`` name.
    no_saved_conversation: bool = False
    # Whether this task's own conversation receives its deferred completions
    # (conversation_delivery_available). False for a task without a
    # conversation: no timer continuation or ``current`` schedule, and command
    # prose never promises automatic delivery. Read it through
    # ``delivers_deferred_completions``, which also honours
    # ``no_saved_conversation``.
    completion_delivery: bool = True

    # ── Multi-tenant plugin visibility allow-list ──
    # Which third-party (``source='plugin'``) tool specs this task may see.
    #   * ``None``  → ALL plugins visible (single-tenant / legacy behaviour —
    #                 e.g. a dedicated app/ deployment that owns its process).
    #   * ``set()`` → NO plugins visible (the safe headless multi-tenant
    #                 default: a shared server never leaks one tenant's
    #                 plugins to another).
    #   * ``{names}`` → only plugins whose ``ToolSpec.plugin_name`` is in the
    #                 set are visible.
    # Built-in specs are NEVER affected by this field. Populated from
    # ``cfg['plugins']`` (per-request) falling back to the
    # ``TOFU_DEFAULT_TOOL_PLUGINS`` env var — see :meth:`resolve_enabled_plugins`.
    enabled_plugins: set[str] | None = field(default_factory=set)
    # The environment-capability snapshot this assembly gates against
    # (lib/tools/environment_capabilities.py). ``None`` reads the process snapshot
    # once at assembly start and records it here; the inventory generator and
    # parity checks pass ``EVERY_CAPABILITY_AVAILABLE`` to stay host-independent.
    environment: EnvironmentSnapshot | None = None
    # Inventory and offline schema inspection do not read optional runtime
    # capability metadata. Actual executable catalogs always use live schemas.
    schema_preview: bool = False
    # The role decision made once at Turn entry (assemble_round_tools). When
    # ``coordinator_scope_known`` is true the coordinator builder uses exactly
    # this scope (``None`` = not this role) instead of re-deriving the role
    # from the Turn's project path, so one Turn cannot assemble two role
    # surfaces. Dispatch grants keep their own validation path.
    coordinator_scope: dict[str, Any] | None = None
    coordinator_scope_known: bool = False

    # ── Mutated by the assembler between phases ──
    current_count: int = 0
    has_base_tools: bool = False
    # Populated only by the opt-in native router.  They are diagnostic state,
    # not a second authority for tool execution.
    routed_spec_keys: set[str] = field(default_factory=set)
    omitted_spec_keys: set[str] = field(default_factory=set)
    # Tool Search policy sidecars.  The registry records provenance while it
    # still knows which ToolSpec produced each schema.  Protocol adapters use
    # these sidecars later; they never ride a non-Responses wire.
    frontend_selected_tool_names: set[str] = field(default_factory=set)
    tool_namespace_by_name: dict[str, str] = field(default_factory=dict)
    # The complete task-local execution surface.  Unlike the wire schema this
    # is never reduced by composer/native exposure or provider-side discovery.
    executable_tool_catalog: list[dict[str, Any]] = field(default_factory=list)
    discovery_policy_by_name: dict[str, str] = field(default_factory=dict)
    script_safe_by_name: dict[str, bool] = field(default_factory=dict)
    # Exposure-only declarations derived from this live catalog epoch.
    direct_wire_tool_names: set[str] = field(default_factory=set)
    # Private retrieval text (ToolSpec family hints plus MCP aliases/intents).
    # It is task-local search data, never serialized into provider tool schemas.
    search_text_by_name: dict[str, str] = field(default_factory=dict)
    # Canonical rich contracts stay server-side and are returned only after
    # Tool Search. Existing schemas receive a read-only v2 adapter here.
    tool_contract_documents_by_name: dict[str, dict[str, Any]] = field(
        default_factory=dict)

    @property
    def tid(self) -> str:
        """The task id as log text (``lib.log.task_log_tag``)."""
        return task_log_tag(self.task_id)

    def plugin_allowed(self, plugin_name: str) -> bool:
        """Whether a ``source='plugin'`` spec named *plugin_name* is visible.

        ``enabled_plugins is None`` → all plugins allowed (legacy / dedicated
        single-tenant process). Otherwise the plugin must be explicitly listed.
        A plugin spec with an empty ``plugin_name`` (a misconfigured plugin
        that didn't get tagged) is treated as NOT allow-listed unless the gate
        is fully open (``None``) — fail-closed, never leak by accident.
        """
        if self.enabled_plugins is None:
            return True
        return bool(plugin_name) and plugin_name in self.enabled_plugins

    @property
    def durable_state_available(self) -> bool:
        """Whether storage-backed tool families may join this task surface."""
        return not bool(self.cfg.get('_storageFreeRuntime'))

    @property
    def delivers_deferred_completions(self) -> bool:
        """Whether timer continuations and command completions reach this task."""
        return (self.completion_delivery and not self.no_saved_conversation
                and self.durable_state_available)

    @property
    def multiroot_active(self) -> bool:
        """True when more than one workspace root is configured for this task.

        Read from ``cfg['projectPaths']`` (the full root list the frontend
        sends; element 0 is the primary, the rest are extras). Used to decide
        whether path-taking tool schemas should carry the ``rootname:`` prefix
        hint. The value is evaluated live for every assembly.
        """
        return self._multiroot_live()

    def _multiroot_live(self) -> bool:
        """Return the current request's multi-root signal."""
        paths = self.cfg.get('projectPaths') or []
        if not isinstance(paths, (list, tuple)):
            return False
        distinct = {p for p in paths if p}
        return len(distinct) > 1

    @property
    def project_ready(self) -> bool:
        """True when this task has a project attached (``project_enabled``).

        Read by the project spec builder (:func:`_build_project_or_code_exec`)
        to gate the project tool family (search_files / find_files /
        write_file / apply_diff / … / run_command).

        This is deliberately live on every assembly: attaching a project adds
        the project tools on the next model round, and detaching it removes
        them on the next model round.
        """
        return bool(self.project_enabled)

    @property
    def project_remote(self) -> bool:
        """True when this task's project is bound to a REMOTE worktree.

        Tool names, descriptions, and parameter schemas stay identical. The
        environment provider emits the local-execution contract in tail user
        context. The binding is evaluated live for every assembly.
        """
        from lib.desktop.remote import remote_worktree_binding
        return remote_worktree_binding(self.cfg) is not None

    @property
    def has_conv_ref(self) -> bool:
        """True when a USER turn actually attached a referenced conversation.

        Enables the conversation-reference tools (``list_conversations`` /
        ``get_conversation``) only when the user genuinely attached a
        conversation via the ``@`` affordance — never because the literal
        token happens to appear in free-form prose.

        Detection, in priority order, scanning **user-role messages only**:
          1. The structured ``convRefs`` / ``convRefTexts`` field — the
             authoritative signal set by the send path when a reference is
             attached (present on raw conversation rows).
          2. The server-projected wrapper signature
             ``[REFERENCED_CONVERSATION`` ... ``title="`` — what
             ``conv_message_builder`` renders with the user message after
             resolving a ref (present on API-built messages, which no longer
             carry ``convRefs``). The ``title="`` guard distinguishes the
             real injected block from someone quoting the bare token.

        Assistant content is NEVER scanned: a conversation *about* this
        feature (where the model quotes the marker, as in this very chat)
        must not self-enable the tools and break the prompt-cache latch.
        """
        if not self.messages:
            return False
        for m in self.messages:
            if m.get('role') != 'user':
                continue
            if m.get('convRefs') or m.get('convRefTexts'):
                return True
            c = m.get('content', '')
            if isinstance(c, str) and '[REFERENCED_CONVERSATION' in c \
                    and 'title="' in c:
                return True
        return False


# ══════════════════════════════════════════════════════════
#  ToolSpec — one self-describing tool (or tool family)
# ══════════════════════════════════════════════════════════

@dataclass(frozen=True)
class ToolSpec:
    """A declarative tool contribution.

    Parameters
    ----------
    key:
        Unique feature key (e.g. ``'search'``, ``'project'``, ``'memory'``).
        Used for de-dup, introspection, and log lines — NOT shown to the LLM.
    build:
        ``Callable[[ToolContext], list[dict]]`` returning the OpenAI-style
        function schemas to add (possibly empty).  Called at request time,
        so do lazy imports here.  May log and may inspect
        :attr:`ToolContext.current_count` / :attr:`~ToolContext.has_base_tools`.
    phase:
        ``'base'`` (counted toward ``has_real_tools``, emitted first) or
        ``'capability'`` (emitted after the base/capability boundary).
    provides:
        Tool names this spec can contribute.  Used for introspection and to
        derive write/idempotent partitioning downstream.  Optional — purely
        informational; the schemas returned by ``build`` are authoritative.
    write_tools / idempotent_tools:
        Subsets of :attr:`provides` that mutate state / may be retried without
        changing their semantic effect.  Idempotency is a contract property;
        it is deliberately not the cache policy.
    cacheable_tools:
        Subset of :attr:`provides` whose successful result may be reused
        within one task. ``None`` preserves the legacy plugin convention that
        idempotent tools are cacheable; an explicit empty set opts a mutable
        observer (for example a live browser page) out of result caching.
    unchanged_receipt_tools:
        Subset of :attr:`provides` whose fresh byte-identical observations may
        use a compact model projection while the prior full projection remains
        in active context. Execution is never skipped by this policy.
    confirmation_tools:
        Subset of :attr:`write_tools` requiring exact approval receipts.
        Default authority is attended human confirmation. Verified skill
        installation additionally accepts the gateway's Auto write-mode grant.
    programmatic_tools:
        Subset of :attr:`provides` explicitly reviewed for execution from an
        OpenAI Programmatic Tool Calling program.  This is intentionally NOT
        derived from :attr:`idempotent_tools`: retry-safety alone does not
        prove that a tool preserves citations/native artifacts, avoids an
        approval boundary, or has a predictable program-facing result.
    category / description:
        Human-readable metadata for tooling and docs.
    gate:
        One short human-readable sentence naming the switch that turns this
        family on (e.g. ``'设置 → 搜索 → 联网搜索'`` or ``'连接浏览器扩展'``).
        Purely diagnostic — emitted by
        ``_introspect.build_tool_inventory`` for headless clients. The
        Settings → 工具 page is a global catalogue and deliberately does
        not render request-local gate state. Never consulted by gating logic;
        the ``build`` callable remains the only authority.
    handler:
        Optional :data:`ToolHandlerFn` that executes this tool's calls.  When
        set, it is auto-synced into the dispatch ``tool_registry`` for every
        name in :attr:`provides` (or :attr:`handler_names` if given).  This is
        what lets an EXTERNAL plugin ship schema + gate + executor from a
        single ``tofu.tools`` entry point — no separate handler-registration
        step in core.  Built-in tools leave this ``None`` and keep registering
        handlers via ``@tool_registry`` decorators in
        ``lib/tasks_pkg/handlers/`` (unchanged).
    handler_names:
        Override the set of tool names :attr:`handler` is bound to.  Defaults
        to :attr:`provides`.  Use this when the handler serves names not listed
        in ``provides`` (rare).
    handler_special:
        If set (e.g. ``'__code_exec__'``), register :attr:`handler` as a
        *special* dispatch key instead of by exact name.
    source:
        Provenance of this spec — ``'builtin'`` (registered by core at import
        time) or ``'plugin'`` (contributed by a third-party ``tofu.tools``
        entry point).  Set automatically by :func:`discover_plugin_specs`;
        built-ins keep the default.  Drives the per-request visibility gate in
        :func:`assemble_tool_list`: ``'builtin'`` specs are ALWAYS evaluated,
        ``'plugin'`` specs only when allow-listed via
        :attr:`ToolContext.enabled_plugins`.  This is the multi-tenant
        isolation seam — see the module-level "Plugin isolation" note.
    plugin_name:
        For ``source='plugin'`` specs, the entry-point name the spec was loaded
        from (e.g. ``'liantong_kb'``).  This — NOT :attr:`key` — is what a
        caller lists in ``config.plugins`` / ``TOFU_DEFAULT_TOOL_PLUGINS`` to
        make the plugin visible.  One entry point may register several specs;
        they all share its ``plugin_name``.  Empty for built-ins.
    catalog_active_only:
        Omit this family from the global Settings catalogue when ``build``
        contributes no live schemas.  Most families deliberately advertise
        their gated surface; data-backed families such as local knowledge use
        this to avoid showing a callable tool before any corpus exists.
    discovery_policy:
        ``'eager'`` keeps the family's schemas on the initial wire surface;
        ``'searchable'`` makes them discoverable through Tool Search while
        retaining them in the immutable task-level executable catalog.
    script_safe:
        Program-child safety metadata, independent of discovery policy.
        It never replaces task-catalog admission, request schemas or the
        ordinary approval/execution boundary.
    result_meta_builder:
        Optional plugin-owned adapter for producing the frontend result
        metadata of names in :attr:`provides`. Core execution reaches this
        callable through :func:`build_tool_result_meta`; it never imports the
        concrete tool family that owns the metadata shape.
    result_recovery_by_name:
        Per-tool overflow recovery policy. ``source`` means the observation is
        cheaply reconstructible from its original arguments and must not be
        copied into the generic artifact store; ``artifact`` is the safe
        default for volatile or expensive results; ``none`` exposes only a
        bounded preview. This is execution policy, not presentation metadata.
    """

    key: str
    build: Callable[[ToolContext], list[dict]]
    phase: str = 'base'
    provides: frozenset[str] = field(default_factory=frozenset)
    write_tools: frozenset[str] = field(default_factory=frozenset)
    idempotent_tools: frozenset[str] = field(default_factory=frozenset)
    category: str = ''
    description: str = ''
    gate: str = ''
    handler: ToolHandlerFn | None = None
    handler_names: frozenset[str] = field(default_factory=frozenset)
    handler_special: str = ''
    source: str = 'builtin'
    plugin_name: str = ''
    # Appended for positional-constructor compatibility with third-party specs.
    programmatic_tools: frozenset[str] = field(default_factory=frozenset)
    catalog_active_only: bool = False
    discovery_policy: str = 'eager'
    script_safe: bool = False
    # Private per-function aliases/intents for local discovery. Appended for
    # positional-constructor compatibility and never copied into wire schemas.
    search_hints: dict[str, str] = field(default_factory=dict)
    # Optional request/UI exposure preference.  ``False`` means omit schemas
    # from the wire while keeping task-available tools searchable and exactly
    # callable. Environment availability is ``environment_requirements_by_name``;
    # tenant/connection availability remains the builder's job.
    exposure_gate: Callable[[ToolContext], bool] | None = None
    # A searchable family can still be explicitly pinned by its own composer
    # toggle. Piggy-backed gates (for example Produce riding Web Search) leave
    # this false so they remain deferred.
    pin_on_exposure: bool = False
    # Native v2 contracts. Appended for positional compatibility; families
    # without them are adapted from their legacy provider schemas.
    contracts: tuple[Any, ...] = field(default_factory=tuple)
    # Appended for positional compatibility with third-party ToolSpec users.
    result_meta_builder: ToolResultMetaBuilder | None = None
    # Appended for positional compatibility. These are writes whose authority
    # needs an exact gateway receipt (human, or a documented Auto-mode grant).
    confirmation_tools: frozenset[str] = field(default_factory=frozenset)
    # Appended for positional compatibility. Idempotency describes retry
    # semantics; this field independently controls same-task result reuse.
    cacheable_tools: frozenset[str] | None = None
    # Appended for positional compatibility. These request-router signals are
    # owned by the family instead of duplicated as key-specific exceptions in
    # lib.tools.routing. Any matching signal exposes this eager family.
    native_route_groups: frozenset[str] = field(default_factory=frozenset)
    # Appended for positional compatibility. Keys must be declared in provides.
    result_recovery_by_name: dict[str, str] = field(default_factory=dict)
    # Appended for positional compatibility. Fresh reads only; never a cache.
    unchanged_receipt_tools: frozenset[str] = field(default_factory=frozenset)
    # Receipt-requiring writes that accept the user's ordinary Auto-mode grant.
    # Manual mode still requires attended confirmation. Default remains deny.
    auto_approval_tools: frozenset[str] = field(default_factory=frozenset)
    # Plugin API version the spec was authored against. The host loads a spec
    # only when this does not exceed the host's PLUGIN_API_VERSION; older
    # plugins keep working until a deliberate major bump. Appended for
    # positional compatibility; built-ins leave the default.
    plugin_api_version: int = 1
    # Appended for positional compatibility. Keys must be declared in
    # provides; values are the tool's OWN execution deadline in milliseconds
    # (declared, not configured per deployment — see
    # ``declared_tool_timeout_ms``). On expiry the call's runtime context is
    # asked to cancel cooperatively and the late result is replaced with the
    # canonical timeout sentinel. The collector's per-call outer bound is the
    # larger of this declaration and the ordinary pool ceiling.
    timeout_ms_by_name: dict[str, int] = field(default_factory=dict)
    # Observe final sealed model inputs without retaining transcripts. The
    # returned bounded receipt commits only after a successful physical request.
    model_input_observer: ModelInputObserver | None = None


    # Appended for positional compatibility. These live tools must remain
    # direct across discovery/budget/PTC projection; this grants no authority.
    direct_wire_tools: frozenset[str] = field(default_factory=frozenset)
    # Handler/schema compatibility is distinct from current tool availability.
    compatibility_tools: frozenset[str] = field(default_factory=frozenset)
    contextual_tools: frozenset[str] = field(default_factory=frozenset)
    # Bundled optional tools retain host name/schema ownership. External
    # entry-point discovery always clears this provenance marker.
    host_owned: bool = False
    discovery_policy_by_name: dict[str, str] = field(default_factory=dict)
    # Appended for positional compatibility. Names (declared in provides)
    # whose every call registers in, reads from or reports into the request's
    # own saved conversation. A request without one
    # (``ToolContext.no_saved_conversation``) never receives them: they join
    # neither its wire nor its executable catalog, whatever routing or Tool
    # Search would otherwise expose. Handlers still refuse a stray call.
    saved_conversation_tools: frozenset[str] = field(default_factory=frozenset)
    # Appended for positional compatibility. Keys must be declared in
    # provides; values name capabilities of
    # ``lib.tools.environment_capabilities.ENVIRONMENT_CAPABILITIES`` the tool
    # needs in this kernel (an executable, a browser, device reachability).
    # While the environment snapshot lacks one, assembly withholds the tool
    # from the wire AND the executable catalog, and a call to it receives the
    # snapshot's actionable refusal. Unlike ``exposure_gate`` (a wire
    # preference that keeps a tool searchable and callable), this is
    # availability.
    environment_requirements_by_name: dict[str, frozenset[str]] = field(
        default_factory=dict)
    # Appended for positional compatibility. Keys must be declared in
    # provides, write_tools and idempotent_tools; built-in families only. Every
    # other side-effecting call still waits for its final response.
    stream_start_by_name: dict[str, StreamStartPort] = field(default_factory=dict)


# ── Module-level registry ─────────────────────────────────
_TOOL_SPECS: list[ToolSpec] = []
_REGISTERED_KEYS: set[str] = set()
_SPEC_LOCK = RLock()

# Declared per-tool timeout bounds (``ToolSpec.timeout_ms_by_name``). The max
# mirrors the pool ceiling's env clamp (1–3600 s); a declared timeout below
# the min would fire before real work starts.
TOOL_TIMEOUT_MS_MIN = 1_000
TOOL_TIMEOUT_MS_MAX = 3_600_000


def _ordinary_claims(spec: ToolSpec) -> set[str]:
    # Policy tables are dispatch authority too. In particular, marking a core
    # write tool cacheable (or relying on the legacy idempotent=>cacheable
    # default) would make repeated calls reusable without replacing its schema
    # or handler, so those names participate in ordinary collision arbitration.
    claims = (
        set(spec.provides)
        | set(spec.write_tools)
        | set(spec.idempotent_tools)
        | set(spec.cacheable_tools or ())
        | set(spec.unchanged_receipt_tools)
        | set(spec.programmatic_tools)
        | set(spec.confirmation_tools)
        | set(spec.result_recovery_by_name)
    )
    if spec.handler is not None and not spec.handler_special:
        claims.update(spec.handler_names)
    return claims


def register_tool_spec(spec: ToolSpec, *, replace: bool = False) -> None:
    """Register a :class:`ToolSpec`.

    Built-ins register at import time (preserving the canonical order);
    plugins register via the ``tofu.tools`` entry point.

    Args:
        spec: The spec to add.
        replace: If ``True`` and a spec with the same ``key`` exists, replace
            it in place (preserving position).  Otherwise a duplicate key is
            rejected with a warning so a misbehaving plugin can't silently
            shadow a built-in.
    """
    with _SPEC_LOCK:
        saved_specs = list(_TOOL_SPECS)
        saved_keys = set(_REGISTERED_KEYS)
        registry_snap = (
            _dispatch_registry.snapshot()
            if _dispatch_registry is not None
            and hasattr(_dispatch_registry, 'snapshot')
            else None
        )
        try:
            _register_tool_spec_unlocked(spec, replace=replace)
        except Exception:
            _TOOL_SPECS[:] = saved_specs
            _REGISTERED_KEYS.clear()
            _REGISTERED_KEYS.update(saved_keys)
            if registry_snap is not None:
                _dispatch_registry.restore(registry_snap)
            raise


def spec_from_descriptor(desc: dict[str, Any], build: Callable[[ToolContext], list[dict]], **overrides: Any) -> ToolSpec:
    """Instantiate a ToolSpec from a pure-Rust descriptor dict plus live Python hooks."""
    cacheable = desc.get('cacheable_tools')
    kwargs: dict[str, Any] = {
        'key': str(desc['key']),
        'build': build,
        'phase': str(desc.get('phase') or 'capability'),
        'provides': frozenset(desc.get('provides') or ()),
        'write_tools': frozenset(desc.get('write_tools') or ()),
        'idempotent_tools': frozenset(desc.get('idempotent_tools') or ()),
        'cacheable_tools': None if cacheable is None else frozenset(cacheable),
        'unchanged_receipt_tools': frozenset(desc.get('unchanged_receipt_tools') or ()),
        'programmatic_tools': frozenset(desc.get('programmatic_tools') or ()),
        'confirmation_tools': frozenset(desc.get('confirmation_tools') or ()),
        'auto_approval_tools': frozenset(desc.get('auto_approval_tools') or ()),
        'compatibility_tools': frozenset(desc.get('compatibility_tools') or ()),
        'contextual_tools': frozenset(desc.get('contextual_tools') or ()),
        'direct_wire_tools': frozenset(desc.get('direct_wire_tools') or ()),
        'saved_conversation_tools': frozenset(desc.get('saved_conversation_tools') or ()),
        'discovery_policy': str(desc.get('discovery_policy') or 'eager'),
        'discovery_policy_by_name': dict(desc.get('discovery_policy_by_name') or {}),
        'search_hints': dict(desc.get('search_hints') or {}),
        'timeout_ms_by_name': dict(desc.get('timeout_ms_by_name') or {}),
        'result_recovery_by_name': dict(desc.get('result_recovery_by_name') or {}),
        'environment_requirements_by_name': {
            k: frozenset(v) for k, v in (desc.get('environment_requirements_by_name') or {}).items()
        },
        'native_route_groups': frozenset(desc.get('native_route_groups') or ()),
        'script_safe': bool(desc.get('script_safe', False)),
        'catalog_active_only': bool(desc.get('catalog_active_only', False)),
        'pin_on_exposure': bool(desc.get('pin_on_exposure', False)),
        'category': str(desc.get('category') or ''),
        'description': str(desc.get('description') or ''),
        'gate': str(desc.get('gate') or ''),
        'source': str(desc.get('source') or 'builtin'),
        'plugin_name': str(desc.get('plugin_name') or ''),
        'host_owned': bool(desc.get('host_owned', False)),
        'handler_names': frozenset(desc.get('handler_names') or ()),
        'handler_special': str(desc.get('handler_special') or ''),
    }
    kwargs.update(overrides)
    return ToolSpec(**kwargs)


def _spec_meta_for_rust(spec: ToolSpec) -> dict[str, Any]:
    return {
        'key': spec.key,
        'phase': spec.phase,
        'source': spec.source,
        'plugin_name': spec.plugin_name,
        'host_owned': bool(spec.host_owned),
        'has_handler': spec.handler is not None,
        'handler_special': spec.handler_special,
        'handler_names': sorted(spec.handler_names),
        'provides': sorted(spec.provides),
        'write_tools': sorted(spec.write_tools),
        'idempotent_tools': sorted(spec.idempotent_tools),
        'cacheable_tools': None if spec.cacheable_tools is None else sorted(spec.cacheable_tools),
        'unchanged_receipt_tools': sorted(spec.unchanged_receipt_tools),
        'programmatic_tools': sorted(spec.programmatic_tools),
        'confirmation_tools': sorted(spec.confirmation_tools),
        'auto_approval_tools': sorted(spec.auto_approval_tools),
        'compatibility_tools': sorted(spec.compatibility_tools),
        'contextual_tools': sorted(spec.contextual_tools),
        'direct_wire_tools': sorted(spec.direct_wire_tools),
        'saved_conversation_tools': sorted(spec.saved_conversation_tools),
        'discovery_policy': spec.discovery_policy,
        'discovery_policy_by_name': dict(spec.discovery_policy_by_name),
        'search_hints': dict(spec.search_hints),
        'timeout_ms_by_name': dict(spec.timeout_ms_by_name),
        'result_recovery_by_name': dict(spec.result_recovery_by_name),
        'environment_requirements_by_name': {
            k: sorted(v) for k, v in spec.environment_requirements_by_name.items()
        },
        'script_safe': bool(spec.script_safe),
        'pin_on_exposure': bool(spec.pin_on_exposure),
        'category': spec.category,
        'description': spec.description,
        'stream_start_entries': [
            {
                'name': name,
                'is_port': isinstance(port, StreamStartPort),
                'key_argument': getattr(port, 'key_argument', '') if isinstance(port, StreamStartPort) else '',
            }
            for name, port in spec.stream_start_by_name.items()
        ],
    }


def _register_tool_spec_unlocked(spec: ToolSpec, *, replace: bool) -> None:
    from lib.tools.environment_capabilities import ENVIRONMENT_CAPABILITIES
    decision = _bridge.call(
        'registry_validate_spec_registration',
        {
            'spec': _spec_meta_for_rust(spec),
            'existing_specs': [_spec_meta_for_rust(item) for item in _TOOL_SPECS],
            'replace': bool(replace),
            'env_capabilities': list(ENVIRONMENT_CAPABILITIES),
            'timeout_min': TOOL_TIMEOUT_MS_MIN,
            'timeout_max': TOOL_TIMEOUT_MS_MAX,
        },
        sanitize=True,
    )
    for msg in decision.get('warnings') or ():
        logger.warning('%s', msg)
    remove_keys = set(decision.get('remove_keys') or ())
    if remove_keys:
        for owner in [item for item in _TOOL_SPECS if item.key in remove_keys]:
            _TOOL_SPECS.remove(owner)
            _REGISTERED_KEYS.discard(owner.key)
            _unsync_all(owner, _dispatch_registry)
    action = decision.get('action')
    if action in ('refuse', 'ignore'):
        return
    if action == 'replace':
        for i, existing in enumerate(_TOOL_SPECS):
            if existing.key == spec.key:
                _TOOL_SPECS[i] = spec
                logger.info('[ToolRegistry] replaced spec key=%s', spec.key)
                _sync_one(spec, _dispatch_registry)
                _unsync_removed(existing, spec, _dispatch_registry)
                return
    _TOOL_SPECS.append(spec)
    _REGISTERED_KEYS.add(spec.key)
    _sync_one(spec, _dispatch_registry)


def all_specs() -> list[ToolSpec]:
    """Return the registered specs in registration order (a shallow copy)."""
    with _SPEC_LOCK:
        return list(_TOOL_SPECS)


def stream_start_port(tool_name: str) -> StreamStartPort | None:
    """The declared stream-start port of ``tool_name``; None holds it until the response ends."""
    for spec in all_specs():
        port = spec.stream_start_by_name.get(tool_name)
        if port is not None:
            return port
    return None


def settle_stream_starts(task: dict) -> None:
    """Reconcile every declared stream-start family for ``task`` (see StreamStartPort)."""
    settled = set()
    for spec in all_specs():
        for port in spec.stream_start_by_name.values():
            if id(port) not in settled:
                settled.add(id(port))
                port.settle(task)


def declared_tool_timeout_ms(tool_name: str, arguments=None, tool_schemas=None) -> int | None:
    """Resolve the admitted schema's wait bound, then fixed declarations.

    ``arguments=None`` resolves the schema's declared maximum. Execution passes
    its exact admitted schemas and arguments; no role-gated catalog is rebuilt.
    """
    if arguments is not None and not isinstance(arguments, Mapping):
        raise TypeError('tool arguments must be a mapping')
    schema = next((tool for tool in tool_schemas or ()
                   if tool.get('function', {}).get('name') == tool_name), None)
    if schema is not None:
        from lib.tools.execution_deadlines import wait_execution_timeout_ms
        try:
            timeout = wait_execution_timeout_ms(schema, arguments=arguments)
        except ValueError:
            if tool_declared_by_registry(tool_name):
                raise
            timeout = None  # an external server's malformed bound declares no wait
        if timeout is not None:
            return timeout
    with _SPEC_LOCK:
        for spec in _TOOL_SPECS:
            value = spec.timeout_ms_by_name.get(tool_name)
            if value is not None:
                return value
    return None


def tool_declared_by_registry(tool_name: str) -> bool:
    """Whether a registered spec declares ``tool_name``; dynamic MCP and custom names are external."""
    with _SPEC_LOCK:
        return any(tool_name in spec.provides for spec in _TOOL_SPECS)


def declared_effect_recovery(tool_name: str, *, default: str | None = 'reconcile') -> str | None:
    """The registered effect-recovery class of a tool, outside any request catalog."""
    with _SPEC_LOCK:
        specs_payload = [
            {
                'key': spec.key,
                'provides': sorted(spec.provides),
                'idempotent_tools': sorted(spec.idempotent_tools),
                'write_tools': sorted(spec.write_tools),
                'compatibility_tools': sorted(spec.compatibility_tools),
                'contract_recoveries': {
                    getattr(c, 'name', ''): c.effect_recovery
                    for c in spec.contracts
                    if getattr(c, 'name', '')
                },
            }
            for spec in _TOOL_SPECS
        ]
    return _bridge.call(
        'registry_declared_effect_recovery',
        {'tool_name': tool_name, 'specs': specs_payload, 'default': default},
        sanitize=True,
    )


def prepare_model_input_observers(task, wire_body):
    """Prepare bounded delivery receipts through the registered tool owner."""
    cfg = task.get('config') or {}
    allowed, denied = cfg.get('toolSpecAllowlist'), cfg.get('toolSpecDenylist', [])
    catalog = task.get('_executableToolCatalog') or []
    names = {str((item.get('function') or {}).get('name') or item.get('name') or '')
             for item in catalog if isinstance(item, dict)}
    names.update((task.get('_toolContractDocumentsByName') or {}).keys())
    with _SPEC_LOCK:
        observers = tuple(spec.model_input_observer for spec in _TOOL_SPECS
            if spec.model_input_observer is not None
            and (allowed is None or isinstance(allowed, list) and spec.key in allowed)
            and isinstance(denied, list) and spec.key not in denied
            and (spec.source != 'plugin' or bool(spec.provides & names)))
    confirmations = []
    for observer in observers:
        try:
            receipt = observer(task, wire_body)
            if receipt is not None:
                confirmations.append(receipt)
        except Exception:
            logger.warning('[ToolRegistry] model input observer refused', exc_info=True)
    return confirmations


def build_tool_result_meta(
    tool_name: str,
    tool_args: dict[str, Any],
    tool_content: str,
) -> dict[str, Any]:
    """Build result metadata through the owning :class:`ToolSpec` seam.

    The neutral fallback preserves the historical metadata shape for tool
    families that do not need a specialized adapter. The callable is invoked
    outside the registry lock because plugin code must never block registry
    registration or introspection.
    """
    with _SPEC_LOCK:
        builder = next((
            spec.result_meta_builder
            for spec in _TOOL_SPECS
            if tool_name in spec.provides
            and spec.result_meta_builder is not None
        ), None)
    if builder is not None:
        return builder(tool_name, tool_args, tool_content)
    return {
        'title': tool_name,
        'source': 'Project',
        'fetched': True,
        'fetchedChars': len(tool_content),
        'url': '',
        'snippet': tool_content[:120].replace('\n', ' '),
        'badge': '',
    }


# ── Handler sync: push spec-attached handlers into the dispatch registry ──
# The dispatch registry (``lib.tasks_pkg.executor.tool_registry``) is created
# AFTER this module is imported, so we can't bind at module-load time.  The
# executor calls :func:`sync_spec_handlers` once at startup; thereafter
# :func:`register_tool_spec` syncs each late-registered spec on its own.
_dispatch_registry: Any = None


def _sync_one(spec: ToolSpec, registry: Any) -> bool:
    """Register *spec*'s handler (if any) into the dispatch *registry*."""
    if spec.handler is None or registry is None:
        return False
    if spec.handler_special:
        bound = registry.register_special(
            spec.handler_special, spec.handler,
            category=spec.category, description=spec.description,
            source=spec.source, plugin_name=spec.plugin_name)
        if bound is False:
            raise ValueError(
                f'ToolSpec {spec.key!r} could not claim special dispatch key '
                f'{spec.handler_special!r}')
        logger.info('[ToolRegistry] synced handler for special key=%s '
                    '(spec=%s)', spec.handler_special, spec.key)
        return True
    names = spec.handler_names or spec.provides
    bound = registry.register(
        set(names), spec.handler,
        category=spec.category, description=spec.description,
        source=spec.source, plugin_name=spec.plugin_name)
    if isinstance(bound, int) and bound != len(names):
        raise ValueError(
            f'ToolSpec {spec.key!r} could bind only {bound}/{len(names)} '
            'handler names')
    logger.info('[ToolRegistry] synced handler for %s (spec=%s)',
                sorted(names), spec.key)
    return True


def _bound_names(spec: ToolSpec) -> set[str]:
    if spec.handler is None or spec.handler_special:
        return set()
    return set(spec.handler_names or spec.provides)


def _unsync_all(spec: ToolSpec, registry: Any) -> None:
    """Remove every dispatch binding still owned by *spec*."""
    if registry is None or spec.handler is None:
        return
    if spec.handler_special:
        registry.unregister_special(
            spec.handler_special, source=spec.source,
            plugin_name=spec.plugin_name)
        return
    names = _bound_names(spec)
    if names:
        registry.unregister(
            names, source=spec.source, plugin_name=spec.plugin_name)


def _unsync_removed(previous: ToolSpec, current: ToolSpec, registry: Any) -> None:
    """Remove bindings a replaced spec no longer owns.

    The current spec is synced first so overlapping names change handlers
    without an observable unbound window. Owner-checked unregister calls make
    this safe when a built-in has already reclaimed one of the old names.
    """
    if registry is None or previous.handler is None:
        return
    old_special = previous.handler_special
    new_special = current.handler_special if current.handler else ''
    if old_special and old_special != new_special:
        registry.unregister_special(
            old_special, source=previous.source,
            plugin_name=previous.plugin_name)

    removed_names = _bound_names(previous) - _bound_names(current)
    if removed_names:
        registry.unregister(
            removed_names, source=previous.source,
            plugin_name=previous.plugin_name)


def sync_spec_handlers(registry: Any) -> int:
    """Bind every spec-attached handler into *registry*; remember it.

    Called once by the executor at startup (after ``tool_registry`` exists and
    the built-in ``@tool_registry`` decorators have run).  Idempotent —
    re-registering the same name is a harmless overwrite.

    Returns:
        Count of specs whose handler was synced.
    """
    global _dispatch_registry
    with _SPEC_LOCK:
        _dispatch_registry = registry
        specs = list(_TOOL_SPECS)
        count = 0
        failed_plugin_keys: set[str] = set()
        for spec in specs:
            if spec.handler is not None:
                registry_snap = (
                    registry.snapshot()
                    if hasattr(registry, 'snapshot') else None)
                try:
                    if _sync_one(spec, registry):
                        count += 1
                except Exception as e:
                    if registry_snap is not None:
                        registry.restore(registry_snap)
                    logger.error(
                        '[ToolRegistry] failed to sync handler for spec=%s: %s',
                        spec.key, e, exc_info=True)
                    if spec.source == 'plugin':
                        failed_plugin_keys.add(spec.key)
        if failed_plugin_keys:
            _TOOL_SPECS[:] = [
                spec for spec in _TOOL_SPECS
                if spec.key not in failed_plugin_keys
            ]
            _REGISTERED_KEYS.difference_update(failed_plugin_keys)
            logger.error(
                '[ToolRegistry] quarantined plugin specs with unusable handlers: %s',
                sorted(failed_plugin_keys))
        return count


class ToolSpecSelectionError(ValueError):
    """Explicit task tool policy is invalid; never fall back to text-only."""

    code = 'invalid_tool_spec_selection'


def _validate_spec_selection(cfg: dict, specs: list[ToolSpec]) -> None:
    """Validate registry keys before builders or experimental routing execute."""
    try:
        _bridge.call(
            'registry_validate_spec_selection',
            {
                'cfg': {k: cfg[k] for k in ('toolSpecAllowlist', 'toolSpecDenylist') if k in cfg},
                'specs': [{'key': s.key, 'provides': sorted(s.provides)} for s in specs],
            },
            sanitize=True,
        )
    except ValueError as exc:
        raise ToolSpecSelectionError(str(exc)) from exc


def assemble_tool_list(ctx: ToolContext) -> tuple[list[dict], bool]:
    """Build the active tool list from registered specs.

    Emits ``phase='base'`` specs first (counted toward ``has_base_tools``),
    then ``phase='capability'`` specs.  The running count and the
    ``has_base_tools`` flag are exposed on *ctx* between phases so specs can
    self-gate.

    Returns:
        ``(tool_list, has_base_tools)``.  ``tool_list`` may be empty.
    """
    tool_list: list[dict] = []
    with _SPEC_LOCK:
        specs = list(_TOOL_SPECS)
    _validate_spec_selection(ctx.cfg, specs)
    # One snapshot revision for the whole assembly. Assembly runs once per
    # turn, so a refresh event changes the next turn's tools, never these.
    if ctx.environment is None:
        from lib.tools.environment_capabilities import environment_snapshot
        ctx.environment = environment_snapshot()
    environment = ctx.environment
    declared_owner = {
        name: spec.key
        for spec in specs
        for name in _ordinary_claims(spec)
    }
    runtime_owner = dict(declared_owner)
    execution_scope = 'available'
    native_mode = 'full'
    selected_native: set[str] | None = None
    try:
        from lib.context_experiment_flags import (
            normalize_context_experiment_flags)
        normalized_tools = normalize_context_experiment_flags(
            ctx.cfg)['tools']
        native_mode = normalized_tools['nativeExposure']
        execution_scope = normalized_tools['executionScope']
        if native_mode == 'routed':
            from lib.tools.routing import routed_native_spec_keys
            selected_native = routed_native_spec_keys(ctx, specs=specs)
            ctx.routed_spec_keys.update(selected_native)
    except Exception as exc:
        # Routing is experimental and must fail open to full exposure and the
        # default all-task-available execution policy.
        logger.warning('[ToolRouter] selection failed for task=%s: %s; '
                       'using full exposure', ctx.tid, exc, exc_info=True)
        native_mode = 'full'
        execution_scope = 'available'
        selected_native = None

    def _enabled(spec: ToolSpec) -> bool:
        # Internal task policies narrow both the visible and executable catalogs.
        allowed = ctx.cfg.get('toolSpecAllowlist')
        denied = ctx.cfg.get('toolSpecDenylist', [])
        if allowed is not None and (not isinstance(allowed, list) or spec.key not in allowed):
            return False
        if not isinstance(denied, list) or spec.key in denied:
            return False
        # Built-ins always evaluated; plugins gated by the per-request
        # allow-list so one tenant's installed plugin can't leak into another's
        # tool surface on a shared server.
        if spec.source != 'plugin':
            return True
        if (ctx.plugin_allowed(spec.plugin_name)
                or (spec.plugin_name == 'image_generation'
                    and ctx.image_gen_enabled and 'plugins' not in ctx.cfg)):
            return True
        logger.debug('[Task %s] plugin spec key=%s (plugin=%s) hidden — not in '
                     'enabled_plugins', ctx.tid, spec.key, spec.plugin_name)
        return False

    def _schema_name(tool: dict) -> str:
        if not isinstance(tool, dict):
            return ''
        func = tool.get('function')
        if isinstance(func, dict):
            return str(func.get('name') or '')
        return str(tool.get('name') or '')

    executable_tool_names = {
        name for tool in ctx.executable_tool_catalog
        if (name := _schema_name(tool))
    }

    def _apply_contribution(spec: ToolSpec, contributed: list[dict], exposed: bool) -> list[dict]:
        native_docs = {}
        for contract in spec.contracts:
            cname = str(getattr(contract, 'name', ''))
            if cname:
                try:
                    native_docs[cname] = contract.search_document()
                except Exception as exc:
                    logger.warning('[ToolRegistry] v2 contract compile failed for %s: %s', cname, exc)
        orig_by_name: dict[str, dict] = {}
        for tool in contributed:
            n = _schema_name(tool)
            if n:
                orig_by_name.setdefault(n, tool)
        mcp_allowed = list(ctx.cfg.get('_mcpAllowedToolCatalog', contributed)) if spec.key == 'mcp' else None
        if mcp_allowed is not None:
            for tool in mcp_allowed:
                n = _schema_name(tool)
                if n:
                    orig_by_name.setdefault(n, tool)
        plan = _bridge.call(
            'registry_plan_spec_contribution',
            {
                'spec': _spec_meta_for_rust(spec),
                'contributed': contributed,
                'mcp_allowed_catalog': mcp_allowed,
                'runtime_owner': runtime_owner,
                'executable_tool_names': sorted(executable_tool_names),
                'exposed': bool(exposed),
                'execution_scope': execution_scope,
                'no_saved_conversation': bool(ctx.no_saved_conversation),
                'env_unavailable': sorted(environment.unavailable.keys()),
                'mcp_read_only': dict(ctx.cfg.get('_mcpToolReadOnlyByName') or {}),
                'mcp_search_text': dict(ctx.cfg.get('_mcpToolSearchTextByName') or {}),
                'native_contract_docs': native_docs,
                'custom_contracts': dict(ctx.cfg.get('_customToolContracts') or {}) if spec.key == 'custom' else {},
            },
            sanitize=True,
        )
        for msg in plan.get('warnings') or ():
            logger.warning('%s', msg)
        for msg in plan.get('contract_warnings') or ():
            logger.warning('%s', msg)
        for item in plan.get('env_withheld') or ():
            logger.debug('[Task %s] %s withheld: environment lacks %s',
                         ctx.tid, item['name'], ', '.join(item['missing']))
        runtime_owner.clear()
        runtime_owner.update(plan['runtime_owner'])
        for tool in plan.get('append_catalog') or ():
            n = _schema_name(tool)
            orig = orig_by_name.get(n)
            ctx.executable_tool_catalog.append(orig if orig is not None and orig == tool else tool)
            executable_tool_names.add(n)
        ctx.direct_wire_tool_names.update(plan.get('direct_wire_add') or ())
        ctx.discovery_policy_by_name.update(plan.get('discovery_updates') or {})
        ctx.script_safe_by_name.update(plan.get('script_safe_updates') or {})
        ctx.tool_namespace_by_name.update(plan.get('namespace_updates') or {})
        ctx.search_text_by_name.update(plan.get('search_text_updates') or {})
        ctx.tool_contract_documents_by_name.update(plan.get('contract_doc_updates') or {})
        ctx.frontend_selected_tool_names.update(plan.get('frontend_selected_add') or ())
        kept = []
        for tool in plan.get('contributed') or ():
            n = _schema_name(tool)
            orig = orig_by_name.get(n)
            kept.append(orig if orig is not None and orig == tool else tool)
        return kept

    def _wire_visible(spec: ToolSpec, exposed: bool) -> bool:
        if not exposed:
            return False
        if (selected_native is None or spec.key in selected_native
                or spec.source == 'plugin'
                or spec.discovery_policy == 'searchable'
                or 'searchable' in spec.discovery_policy_by_name.values()):
            return True
        ctx.omitted_spec_keys.add(spec.key)
        logger.debug('[Task %s] native spec key=%s hidden by routed exposure',
                     ctx.tid, spec.key)
        return False

    def _run_phase(phase_name: str) -> None:
        for spec in specs:
            if spec.phase != phase_name or not _enabled(spec):
                continue
            exposed = bool(spec.exposure_gate(ctx) if spec.exposure_gate else True)
            ctx.current_count = len(ctx.executable_tool_catalog)
            try:
                contributed = spec.build(ctx) or []
            except Exception as e:
                from lib.agent_core.tool_errors import MCPDeclarationError
                if isinstance(e, MCPDeclarationError):
                    raise
                logger.error('[ToolRegistry] spec %s build failed: %s',
                             spec.key, e, exc_info=True)
                contributed = []
            contributed = _apply_contribution(spec, contributed, exposed)
            if _wire_visible(spec, exposed):
                tool_list.extend(contributed)

    _run_phase('base')
    ctx.has_base_tools = len(ctx.executable_tool_catalog) > 0
    _run_phase('capability')
    return tool_list, ctx.has_base_tools
