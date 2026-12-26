# Production substrate

> **Cutover note (2026-12-07):** Python-era paths in this map are historical.
> Current owners are the crates in [`../PACKAGE_MAP.md`](../PACKAGE_MAP.md); verify
> a path with `git ls-files` before following it.

This domain is the shared execution layer for long-running “prompt to deliverable” capabilities. It owns job lifecycle, deterministic stage graphs, checkpoint recovery, deduplication, and shared content/research contracts. Motion video, slides, long-form reports, research, and paper podcast remain separate recipes with their own quality rules.

## Ownership

| Concern | Owner |
|---|---|
| Fixed agent-tool definitions, typed nodes and stage compilation | `packages/tofu-media-studio/`, `contracts/agent_tool_workflow_v1.schema.json` |
| Stage graph and checkpoint file | `packages/tofu-media-studio/` |
| Demand workers and joined pool observations | `packages/tofu-media-studio/` |
| Long-job registry, deduplication, retention | `packages/tofu-media-studio/` |
| Crash-resume manifest and rescan | `packages/tofu-media-studio/` |
| Media-neutral narrative/source contracts | `packages/tofu-media-studio/` |
| Time-aware research evidence and gates | `packages/tofu-media-studio/` |
| Finite background model/image transport budgets | `packages/tofu-media-studio/`, `packages/tofu-media-studio/` |
| Generic task discovery and streaming | `packages/tofu-front-rs/host/src/routes/`, task runtime |
| Shared candidate critic and blind A/B (slides, film, documents) | `packages/tofu-media-studio/` |
| Capability recipes | `lib/motion_video/`, `packages/tofu-media-studio/`, `packages/tofu-research/src/research/` (reports; staged papers/resumes in `packages/tofu-research/src/research/`, [`DOCUMENT_PIPELINE.md`](../DOCUMENT_PIPELINE.md)), `packages/tofu-research/`, `packages/tofu-paper/` |
| Binary publication | each capability’s artifact/deliverable service |
| Headless launch contract, model-free preflight, run outcome taxonomy | `packages/tofu-media-studio/`, `contracts/deliverable_launch_v1.schema.json`, CLI `scripts/ run` ([below](#headless-deliverable-launch-contract)) |

`lib.production` is the only public Python entry point for shared production contracts. A capability imports the specific owner module when it needs a narrow dependency. Historical capability-local copies and import shims are not part of the architecture.

Both `lib.production` and `lib.motion_video` are lazy compatibility facades. A focused capability-runtime import establishes the durable task/dedup authority without importing stage graphs, research, crash-resume scans, render-chain probes, audio processing, or quality recipes. Those owners resolve at the explicit recipe/request boundary; adding a package export must not turn route registration into recipe initialization.

**Task inventory — Problem:** generic task listing built public rows and compact
WorkUnits for every owned match before discarding rows outside the requested page.
**Decision:** filter each owned runtime snapshot, retain the exact total, apply the
same stable descending `created_at or 0` ordering, and project only the requested
page. Kind fallback, status/metadata filters, optional-runtime failure isolation
and the separate artifact-quality axis remain unchanged. A selected row's
projection failure still propagates. **Alternatives rejected:** an early scan
cutoff loses the exact total and newest rows; another cache adds identity and
invalidation owners; a heap is unnecessary to remove the dominant projection work.
Specs: the owning crate's test suite and the shared
WorkUnit/quality-axis tests. benchmarks/ (retired to git history) compares frozen
trees with identical response and fixture digests; its counts and warm CPU clocks
exclude storage, HTTP encoding and startup.
Three alternating fresh-process pairs on the same seeded 1,000/10,000-task
fixtures (80% owned, requested page 50) reduced compact projections from
800/8,000 to 50. Median per-process CPU medians were 1.329→0.285 ms and
17.125→3.735 ms; all complete-response digests agreed. The 10-task control
still projected all eight owned rows (0.023–0.037 ms before, 0.024–0.026 ms
after). These are warm component observations, not application throughput.

**Motion identity — Problem:** topic launches, recovery and asset revisions
overwrote TaskRuntime's `kind` with source/asset choices, breaking the declared
`motion-video` work-unit identity and video download projection.
**Decision:** runtime `kind` stays `motion-video`; `source_kind` describes film
input and `asset_kind` describes a revision's retrieval choice. Manifests write
`source_kind` plus the historical `kind` field for existing disk readers;
recovery prefers `source_kind` and maps old source-valued `kind` without
overwriting runtime identity. Tool input `style.kind` remains unchanged.
The added field measured 26 bytes for `topic`/`paper` and 27 for `scenes` with
the shipped JSON writer; it stays in the one overwritten `job.json`, with no
new file, history or retention policy.
**Alternative rejected:** permitting reserved-field writes or compensating in
each API projection leaves the task carrier's identity inconsistent.
Specs: `test_motion_video_identity`, asset-revision and work-unit contracts.

**Initial-film admission — Problem:** HTTP, paper abstracts and Chat tools each
minted tasks, prepared job files, mutated live task fields and submitted workers;
HTTP check/create could race, and preparation failures left pending tasks.
**Decision:** `packages/tofu-media-studio/::start_motion_video` owns that sequence
through the existing production claim and TaskRuntime. It scopes dedup keys to
the explicit owner, supplies the complete engine parameters to the claim,
writes sources only for a winning claim and settles preparation/submission
failure through the runtime. HTTP retains request validation and source identity;
paper retains report/source/budget gates and its early lookup before model work;
Chat requests fresh work with explicit visual quality; storyboard review runs
only when the user asked to review it (`review_storyboard`).
Paper force replaces its live index; podcast force bypasses completed cache only.
Initial films use one worker entry; recovery and revision tasks keep their own
domain entry points. Joined starts create no job directory and perform no worker
submission; a new initial film retains the same one directory/source write as
before. No renderer, stage, worker quota or provider transport is added.
**Alternatives rejected:** a generic callback launcher hides domain policy;
keeping three submit sequences lets their cancellation/error ownership diverge.
Specs: `test_motion_video_admission`, paper media, engine and API contracts.

**Author-gate unit verification — Problem:** the synthetic neuter case repeated
a tool reply while opening real Chromium for advisory fill, coupling a static
quality assertion to browser teardown and timing out under host I/O pressure.
**Decision:** the paired specification feeds deterministic browser measurements
and renderer reports into the real author/quality logic, then lets the fake model
finish naturally. The same junk HTML must degrade with the static gate intact
and be admitted only when that gate is deliberately disabled. Browser-backed
fill and publication remain covered by their own suites.
**Alternative rejected:** stubbing the final verdict or increasing timeouts
would hide a missing quality gate or leave the irrelevant browser dependency.

**Verified film revision — Problem:** revision workers duplicated the final
audio-selection path and wrote into the published film before checking success
or cancellation. A partial codec write could therefore replace a valid film;
an `ok` result without a new file could falsely reuse the previous deliverable.
**Decision:** `packages/tofu-media-studio/` owns copy/mux/mix selection,
byte receipts, media observation and atomic replacement for initial films and
revisions. `revision_media` owns one private candidate directory per active
revision. The shared timeline/media gates check dimensions, finite frame rate
and duration, and requested audio before publication; byte receipts bind the
probe and publication to the same file. Failed or cancelled attempts retain the
last published film and clean only their own candidate. Worker task settlement,
initial film stages/checkpoints and domain quality gates keep their existing
owners. Scene, narration and subtitle inputs remain separately owned preparation
state; this boundary does not make those earlier edits transactional.
Each active revision adds one reconstructible candidate file in its own
directory beside the published film; active disk use therefore follows output
size and accepted concurrent work, without a capacity admission limit. The
three worker specifications measure one directory while probing and zero after
normal settlement, with the synthetic candidate's byte size recorded in JUnit.
Cleanup errors are logged without replacing the original task outcome. Abrupt
process termination or denied cleanup can leave an orphan directory; there is
no automatic orphan sweep in this boundary. An operator may remove a named
`.revision-media-*` directory only after verifying its worker has ended; never
remove the parent job or a sibling's live candidate to reclaim this scratch.
**Alternatives rejected:** backing up after a failed in-place write exposes
partial media first; copying publication logic into each revision repeats the
gap; serializing all revision tasks is unnecessary for candidate ownership.
Specs: `test_motion_video_revision_publication`,
`test_motion_video_workflow`, `test_motion_video_edit`.

Human outline/storyboard review is opt-in (`review_outline` /
`review_storyboard`). It registers the owner-bound guidance waiter before
publishing its card and passes the recipe's cancellation probe into the wait.
Cancellation, admission rejection, or an unavailable response never approves
production or writes a successful gate checkpoint; publication failure releases
the waiter. See [execution modes](../TASK_EXECUTION_MODES.md#publish-only-answerable-human-requests).

### Review defaults and process ownership

Problem: Chat forced an outline (slides) and storyboard (video) review on every
job, and the job waited for it without a timeout. Once conversations moved into
the resident execution process (2026-11-06), the API process could neither see
those work units nor answer their gates: `GET /api/v4/tasks/{id}` answered 404,
the card said "reconnecting" forever and the job never continued.

Decision (owner, 2026-11-09): Chat generates from the pipeline's own plan; a
review gate runs only when the user explicitly asks to review the plan first
(tool arguments `review_outline` / `review_storyboard`, default false; the job
manifest persists them, so a respawned job keeps the choice and older forced
gates no longer apply). A work unit lives in the TaskRuntime of the process that
started it — Chat tools start them in the execution process, HTTP starters in
the API. The task read and abort routes and the shared human-response endpoint
answer from the API process first, then ask the verified execution incarnation
through the private execution control (`contracts/command_control_v1.json`:
`task_view`, `task_abort`, `guidance_answer`). An unconfirmed owner is 503, never
404; a 404 is final, and the card then reports that the task is no longer
tracked and stops polling.

Alternatives considered: keeping the mandatory gate with a timeout (still
delays every job and adds a tuning knob); persisting WorkUnit snapshots in
storage (does not answer a live gate and adds a second lifecycle record);
running Chat-started jobs in the API process (loses execution ownership across
API-only restarts); enabling the distributed runtime-state store in personal
mode (a second answer path beside the existing private control).

## Agent-based tools

**Problem:** a semantic tool can contain model work without being a free-form
delegated agent. Unclassified recipe callbacks obscure node boundaries, permit
malformed outputs to reach later stages, and make graph changes invisible to
checkpoint reuse. Ending Chat as soon as one producer accepts work also drops
later actions in the same human request.

**Decision:** `AgentToolWorkflow` is an authored sequence or independent sibling
batch of `WorkflowNode(Stage(...), execution, output_schema)` declarations.
Its JSON descriptor follows `agent_tool_workflow_v1.schema.json`. Definition,
callback bindings and all output schemas are validated before the first node.
Output must be finite JSON and pass its schema before the existing domain gate.
Models may generate content, evaluate it or propose changes inside a node;
they cannot supply callbacks, change the next node, omit gates or declare the
artifact delivered. Input admission, explicit owner/model/tool permissions and
final artifact acceptance retain their existing domain owners.

`run_workflow` compiles to `run_stages` or `run_independent_stages`; it owns no
model loop, executor, task, timer or durable status. Model nodes reuse existing
dispatch/invocation and cancellation ports. Independent work starts on demand;
data-dependent fan-out is constructed by trusted recipe code from validated
upstream data. Descriptions and workflow-start events are provenance, never
execution or scientific-success evidence.

Each checkpoint carries a contract fingerprint over workflow identity, revision,
node schema/policy and the preceding sequence. A changed node invalidates its
dependent suffix. Independent siblings have separate fingerprints. Legacy
checkpoints retain their existing semantic version/TTL checks and must pass the
new structural and existing domain gates before adopting a fingerprint; adoption
preserves the original timestamp and does not replay model or publication work.
An adoption write failure leaves the original checkpoint intact and refuses
progress. The existing job owner still owns immutable input/workdir identity.

Retention measurement: a synthetic ten-node graph adds 970 bytes to the existing
JSON checkpoint file (one 64-hex contract field per node), with no extra files or
checkpoint rows and unchanged checkpoint timestamps. Its compact UTF-8 workflow
descriptor is 1,679 bytes. Workflow-start events share the existing bounded task
event retention; they do not copy artifacts, model messages or lifetime history.
This measures serialized metadata, not rendering throughput or model quality.

Current adopters are the complete slides and film graphs, research deliverable
stages, and long-form planning, independent sections and assembly. Film production
includes storyboard, human review, narration, timeline, composition, rendering,
concatenation, subtitles, muxing, final verification and publication. The topic
research/script/timeline recipe remains a nested planning workflow; its receipt
alone is not film delivery.
Semantic `produce_*` tools remain separately discoverable in normal Chat.
Acceptance returns the existing task handle and allows Chat to complete other
requested actions. Production continues after the reply and reports its actual
quality through the existing WorkUnit. Explicit dependency waits retain their
separate suspension policy. No mode switch or repeated model polling is required.

**Alternatives considered:** a free `spawn_agent` prompt would leave graph and
acceptance to the model; a second workflow engine would duplicate recovery and
authority; metadata without runtime validation would not prevent invalid
handoffs; forcing a Chat stop on every accepted task loses compound requests.
Structural validation does not establish visual quality, factual correctness,
or research capability growth; existing quality/evidence owners still do that.

### Film workflow and publication

**Problem:** the film worker kept rendering, assembly and delivery inside one
imperative function after the declared storyboard workflow. Scene-level media
checks did not validate the final muxed film, and assembly could overwrite an
existing published file before a failure or cancellation was observed.

**Decision:** `packages/tofu-media-studio/` declares eleven typed nodes
over the same stage executor. `engine` retains job settlement and revision
entry points. Model calls, browser/codec subprocesses, joined scene workers,
human approvals, quality degradation and no-regression scene commits retain
their existing domain owners. Each boundary records finite JSON artifacts;
binary data stays in files. Film nodes explicitly re-enter their callbacks on
recovery: existing storyboard, approval, TTS, composition and media caches decide
what remains valid. A completed orchestration receipt cannot skip checking a
mutable media file or cancellation. Valid narration and rendered scenes are
reused without repeating paid generation.

Assembly writes `final.pending.mp4`. Verification checks nonempty bytes, final
resolution, frame rate, complete timeline duration and required audio, and binds
that probe to a SHA-256 receipt. Publication rechecks the bytes and cancellation
before atomically replacing `final.mp4`; only afterward can the job owner report
delivery. Failures before publication preserve the old film. Cancelled jobs
persist `aborted`, so startup recovery does not restart them as unfinished work.
The silent baseline stays available for later subtitle revisions. This protects
the final MP4 publication boundary; companion files are not a multi-file atomic
transaction. Scene-edit operations retain their existing revision contracts.

Cinema previews and MP4 renders blend shots before drawing timed overlays.
The compositor saves the outgoing frame without overlays so a crossfade cannot
carry expired text into the next shot. Previews and MP4 renders use the same
rational frame rate passed to FFmpeg. Burned vector captions map each SRT or
WebVTT boundary to the first global frame at or after that millisecond using
integer arithmetic. The start frame is included and the end frame is excluded,
so adjacent cues switch on the same frame even at fractional rates.

Cinema contact-sheet previews composite only the midpoint of each shot.
Transitions end before that frame, so the compositor can seek directly to it
and keep global overlay and label timing. Receipt-only requests skip frame
composition. Both paths validate every shot source and report the full timeline.
Previews retain one source frame per shot for a sheet, holding the last frame
if the source ends early, and no sequence pixels for a receipt. The video
reader drains and counts the entire FFmpeg RGB24 stream under the same byte
limit and deadline. For sorted PNG/JPEG directories, the reader fully decodes
each image in turn to catch damage beyond the header, converting only retained
frames to floating-point RGB. Empty sequences, partial frames and overflowing
timeline totals fail validation.

Cinema prepares vector overlays once per render. To avoid retaining and
scanning a full canvas per cue, it packs each painted row from the first
through the last nonzero alpha pixel, preserving faint edges and transparent
gaps. It keeps the full raster when scaling is needed or when the packed
pixels and row index would take as much space.

Cinema multi-title overlays (`title_overlays`) pre-render per-`(title, shot)`
curved SVG layers against each overlapping shot's real anchor parabola and
per-shot framing/grading/push overrides (`sag_target`, `max_scale`, `target_x`,
`flip_x`, `chroma_scale`, `dy_offset_px`, `push_ease`, `title_ink`). First-frame
preparation (`cinema_prepare_first_frame`) rescales `lock.json` framing
proportionally when target dimensions differ from the locked canvas (using
stored `canvas_width`/`canvas_height` or legacy `cover_scale` ratio).
Pre-spend quotes (`cinema_cost_quote`) preserve each catalog entry's declared
`currency` (`USD` or `CNY`) in `totals_by_currency` without mislabeling CNY as
USD, converting to USD only when an explicit `cny_per_usd` rate is supplied and
comparing cheaper alternatives within compatible currencies. Split-screen
comparison (`cinema_compare_versions` with `layout: "side_by_side"`) and
Process-vs-Output showcase reels (`cinema_compose_showcase` in
`cinema/showcase.rs`, also callable directly via `tofu-cinema-cli`) stream
decoded RGB24 video frames via `Rgb24FramePipe` with O(1) frame memory,
batch-rasterized Chromium HTML panels/HUDs, audio passthrough, and fail-closed
`ffprobe` A/V QA.

Speech recommendations and narrated slide cuts use cumulative positions in
the stitched 48 kHz WAV. Each shot runs to the first frame at or after its
trailing pause, with at least one frame per shot. The 24 and 30 fps totals
sum those allocations. Rounding each clip separately would add frames
throughout the film. SRT, WebVTT and cue timestamps share millisecond rounding
of the speech boundaries, excluding pauses.

Cinema audio analysis detects onsets only for `pick`, `strokes` and `cuts`.
The `notes` report tracks pitch directly, and `arc` measures per-second levels
and a short frequency profile around the title drop. A score render therefore
runs one full-track onset scan with cut verification and zero without it.
Each scan for onsets, chroma or spectral averages reuses one FFT buffer and
scratch space. Onset detection keeps the previous log magnitudes and one
flux value per window for median thresholds, avoiding a full track of spectra.

Subtitle burn evidence is preserved through the subtitle node into the final
owner-facing result: `safe_box_checked` counts verified samples and
`subtitle_vertical_inconclusive` retains timestamped bounding boxes for samples
whose ink touches a vertical frame edge. Edge contact in an already-cropped
frame cannot prove clipping, so those samples are neither refused nor counted
as verified. Inset ink, horizontal overflow and no-ink behavior stay distinct.
The evidence stays in the authoritative final result and persisted publish
receipt, not in public phase metadata or a new pipeline or store. The existing
burn phase contract remains unchanged.
A deliberate unburned run reports zero checked and an empty inconclusive list,
which does not certify subtitle visibility. Tests in
`test_motion_video_workflow` cover verified, ambiguous and failed burns through
final settlement with synthetic media seams; they do not prove codec rendering.

Retention: one overwritten `film_state.json` contains eleven current stage
receipts, with no per-attempt history or new task store. It is retained with the
job. The one-scene/eight-second offline fixture measured 20,768 bytes for this
file (including path references and quality data); this is metadata evidence,
not a real-video size or throughput estimate. At most one pending final MP4
exists and is removed on failure/cancellation;
it becomes the final file on success. Deliberately silent jobs now retain their
silent baseline instead of moving it away: the extra durable media bytes equal
that baseline's size. Narrated jobs already retained it.
An installed-FFmpeg smoke test encoded an eight-second 320×180 color fixture:
the silent baseline was 8,302 bytes and the narrated final was 17,564 bytes.
This checks real codec/concat/mux/probe behavior, not browser capture, visual
quality or representative video compression.

**Alternatives considered:** a second video executor would duplicate lifecycle
and cancellation; wrapping the whole engine in one opaque node would still hide
the delivery boundaries; trusting completed stage receipts would skip mutable
artifact checks; checking after replacing the published file cannot preserve the
previous deliverable on failure. Video-specific validation belongs in nodes,
not in a separate agent execution mechanism.

Verification: the owning crate's test suite exercises the
real worker and stage executor with codec/TTS seams, including invalid final
media, lost audio, missing output, checkpoint-write failure, cancellation,
post-verification byte changes, and reuse of validated narration/scene renders.

Verification: the owning crate's test suite, checkpoint
revalidation and consumer recipe suites. The `agent_tool_continuation` transport
replay drives real Chat, tool dispatch, producer admission, a later file-write
round and terminal settlement; expensive rendering/worker launch are isolated.


## Execution model

1. The capability validates the request and derives a stable deduplication key.
2. Capabilities with a mandatory local render chain prove it before task creation. Slides import Playwright, prepare native Chromium paths, and smoke launch Chromium once per worker process; a wrong `.tofu_env.json` authority therefore fails at admission instead of after research and page authoring.
3. `ProductionRuntime` atomically joins existing live work or creates one task.
4. The capability writes a minimal owner-scoped job manifest before spawning.
5. Its recipe invokes `run_stages`, or `run_independent_stages` for true siblings, with explicit names, gates, retry limits, checkpoint versions, freshness windows, and owned demand workers.
6. Each successful stage atomically commits one JSON-serializable checkpoint.
7. Capability code publishes a final artifact only after its final quality gate passes. Publication is a terminal resumable stage: an unconfirmed write blocks success, while its bounded retries never repeat upstream model work. The capability then settles the generic task exactly once.
8. Startup rescans manifests still marked running and reconstructs their tasks; the stage graph skips only valid complete checkpoints.

Heavy media is referenced by path/artifact identity, never embedded in stage JSON, task events, or logs. A process exit code alone is not a quality verdict.

Long-form report starts atomically join identical live work. Their depth profile fixes 3/5/8 unique headings; a start naming any other `depth` (or a non-string `lang`) is refused as a field-named `BadRequest` before a task exists, as are the slide starter's unsupported `size`, over-long `topic`/`style`/`model` and unknown `creative_mode`. Research checkpoints expire after six hours; section checkpoints bind every prompt input, and assembly checkpoints bind every Markdown input. One section batch constructs its immutable report/evidence/instruction prefix once and appends only the heading-specific task; the prompt-layout revision invalidates older section checkpoints. This preserves independent quality gates and resume while exposing the full research packet as a provider-cache prefix instead of diverging before it. A conversation-scoped report settles only after its artifact ID is confirmed. Independent judge/section calls use the launch-probed 1..2 personal per-job fan-out (distributed 4, hard ceiling 8); task admission bounds the process-wide multiplier. Section calls overlap without increasing their logical count, so N sequential model waits become a work-conserving bounded batch. Reconstructible enrichment uses strict billing-stop admission, a launch-probed finite 429 allowance, and immediate yield to known shared contention; durable background production instead caps actual upstream 429s at 4..8 on personal machines (distributed 16, hard ceiling 64) with two hard-error slot attempts, while interactive chat retains its separate retry policy. Slide outlines, page authors, and QA repairs use it. Independent pages overlap behind the 1..2 personal LLM fan-out and checkpoint immediately by exact prompt/model/round policy plus bounded YAML hash and zero-LLM validation; only authored pages are reusable, so a restart or one corrupt/changed page does not repay for the rest of the deck and a transient fallback gets another chance.
Slide publication is strict at semantic boundaries: every page must pass the author contract after one missing-page retry, every page must render a preview, and deterministic layout QA must clear all remaining overflow/collision findings. Fallback YAML remains only as a valid retry diagnostic; it cannot produce a successful PPTX. Visible text rejects internal planning phrases and research IDs, while chart values absent from the page evidence are returned to the author instead of shipping invented benchmark scores. Generated-asset or optional VLM outages remain explicit `artifact_quality` degradation evidence. Page-author prompts place the immutable deck/theme/text-style/grounding/design-bible/PPTD contract before page number, brief, assets, and sources. Each page remains independently hashed, cached, repaired, and checkpointed; an input version change invalidates pages authored under an older prompt layout. One frozen batch context reads and formats the theme, bible, and cheatsheet once; cache preflight and owned page workers share it without retaining full prompts.

Slides accept an optional `material` input, taken whole (no character cap; see "Source coverage at the outline and authoring stage"), alongside the short `topic`. Problem: a deck that must reflect the user's own work (an interview/work retrospective, a project report) could only be driven by a ≤4000-char `topic` plus public web research, so a full curated evidence brief was rejected by `normalise_slide_topic` and the pipeline would have invented or web-substituted the numbers. Decision: `normalise_slide_material` normalises the new input, `start_slides_job` persists it in the manifest and includes it in the dedup key, `build_deck_from_topic` carries it into the recipe context, the research stage attaches it as `supplied_material`, and `_build_outline_prompt` injects it as an AUTHORITATIVE block before the audience/evidence guidance, instructing the author to reproduce its facts, figures, dates and attributions faithfully, never to replace them with web-card or remembered values, and to keep team-result attribution. Omitting `material` leaves the previous topic-only behavior byte-identical. Alternatives rejected: raising the `topic` limit (would change its short-title semantics and dedup identity for every existing deck) and letting callers paste a long brief into `topic` (rejected by the existing bound). Verify with the owning crate's test suite.

Slides and topic-driven motion video accept `creative_mode=director|standard`. `standard` is the one-plan A/B control. `director` sequentially drafts two contrasting plans, screens each through the existing deterministic fact/current-state gate, then spends at most one bounded critic call to select the stronger valid candidate. The selected plan records candidate count, winning lens, reason, fallback scores, critic scores, and usage; failed critics fall back to a deterministic richness/diversity score. Creative mode is part of dedup and outline/script checkpoint identity, so switching an experiment arm cannot reuse the other arm's plan. Direct legacy/internal calls that omit the field retain one-plan behavior, while public production defaults to `director`.

A background slide task mints one bounded model-routing-v2 group from the explicit task owner and carries its provider pin into every worker thread. Outline, page authoring, image generation, edit, and visual QA therefore use the initiating user's authorized paid or local routes instead of process-global credentials. The route group is disposed when the stage graph settles. A candidate that cannot initialize is retained as bounded degradation evidence and skipped; only the runnable authorized candidates enter dispatch fallback. The high-level producer tool returns one accepted-task receipt. Once accepted, root chat cleanly ends that model turn; the generic task stream/panel owns all subsequent progress and terminal quality. The model does not poll the task in a second loop or infer completion from intermediate files.

PPTD pages may additionally declare semantic `metric`, `quote`, `comparison`, `timeline`, `process`, and `code` components. Parsing expands them once into the existing editable text/shape/line primitives before validation, preview, repair, and PPTX export; no second renderer model or flattened page is created. Native category charts support bar, column, line, pie, area, doughnut, and radar in both SVG preview and OOXML export. Deck plans carry an explicit visual modality, visual anchor, and next-page handoff so independent page authors receive global continuity rather than layout-only hints.

Public production PPTX export is portable-font strict. Every effective family and style slot is collected from actual text/table runs and native chart labels, common audited CJK aliases are canonicalized to the embedded face's real family name, and the artifact records used, embedded, and missing families. Any missing family fails the export gate instead of silently relying on Office substitution. Two-point arrows are native connectors with exact endpoints; semantic process chevrons carry an explicit adjustment shared by browser preview and OOXML. For decks of at least four pages, the outline gate also requires at least four layout archetypes and four visual modalities before page authoring begins.

Shared production research retains 12 rows per query lane and reuses discovery titles; survey/harvest use one owner-scoped arXiv-indexed projection, metadata-only for harvest; survey uses one body plus one batched report query, capped at 6,000 chars without auxiliary JSON. Survey gates cap 12 clusters/40 matrix rows/20 gaps/40 ids per entry and ground 20 unknown ids in one request with visible truncation. Standalone research keeps 3..12 ideas, 20 seeds and 2,000-char directions with exact manifest identity. Task affinity/memo caps prior probes at 20; a serial rubric warms its prefix before launch-probed 1..2 bounded judge workers.
Research Foundry actions are ordinary `research-action` production tasks but are deliberately not crash-replayed after an external write may have started: an unknown third-party MCP tool cannot be assumed idempotent. The owner must inspect its external state and explicitly start a new action. Workspace CAS then prevents the result of a long action from overwriting edits made while it ran. Tool output excerpts/digests and provider artifact references settle into the versioned program; task streams remain bounded progress projections.
Slide image generation submits every independent image on demand (the fixed `TOFU_PRODUCTION_IMAGE_FANOUT` hint of 4 only keeps idle workers warm), with a fixed upstream-429 allowance of 8 personal / 16 distributed (hard ceiling 64) and two total hard-error attempts. A deck admits at most six generated images and 20 caller images; individual images are capped at 20 MiB and caller/remote channels at 192 MiB. Downloads and local copies stream to atomic files. Generated and remote caches bind semantic input, path, byte size, and SHA-256; URL-derived remote filenames prevent restart collisions, and stale reconstructible files are reclaimed. Independent page VLM reviews also start on demand; exact prompt/model/token/pixel digests reuse only validated structured findings, while a changed page invalidates that page plus the deck contact sheet. Visual QA rejects previews above 16 MiB before base64 allocation. Preview rendering bounds geometry, pages, and PNG bytes before Chromium allocation/publication, checks abort between pages, and waits on actual fonts/images/layout instead of adding a fixed 400 ms sleep to every page.

Podcast and motion TTS use their configured worker values for idle reuse only; eligible segment synthesis starts on demand. Audio validation and provider errors remain distinct from worker admission. Motion narration persists a versioned text/timing/settings/file-hash manifest immediately after synthesis, so only an exact bounded checkpoint can suppress paid TTS on resume. Motion scene-author prompts put the shared frame, hard requirements, composition contract, craft guide, and skeleton before scene identity, duration, narration, assets, and frame packet. Each scene retains its own bounded agent loop, quality gate, draft recovery, and template degradation; prompt prefix reuse never makes one scene depend on another's output. One frozen, lazily prepared film context reads and formats that prefix once for initial authors and visual-QA repairs; a fully resumed film does not prepare it. Missing scene authors start on demand, including when optional dependency prewarm fails. Font and craft first-install writes serialize by physical destination in their source owners; unrelated scene work has no worker window. Static gates and no-regression adoption remain on the caller. Abort or fatal commit failure stops unpublished work and drains owned authors; active drafts remain recoverable. The selected motion blueprint already travels in each frame packet. The deeper optional craft catalog is installed and indexed only for scenes that explicitly set `allow_craft_browse`; ordinary production scenes perform neither operation. Storyboards also preserve bounded renderer-neutral `media_queries` and a visual modality. The deterministic film plan records ordered renderer candidates (HyperFrames is the installed/resumable adapter; Remotion, Motion Canvas, and Manim are optional future lanes) and injects the request into the scene frame packet. At most one stock request per scene is materialised into lifecycle-bound scene storage. Pexels photo/video retrieval is optional behind `PEXELS_API_KEY`, uses only trusted HTTPS Pexels media hosts, accepts at most 16 MiB per image or 32 MiB per video, and records provider/creator/page links in `media_attribution.json` plus a user-downloadable text ledger, and the silent source card visibly adds `Media: Pexels.com`. Provider absence, web-capture absence, bad MIME, oversize data, or outage is an explicit quality finding rather than an invented path. No credential enters a task, checkpoint, log, or attribution record.
Motion visual QA stores at most one successful result per scene behind a 64 KiB file cap. Exact contact-sheet pixels, prompt/theme, model, and dispatch settings must match before a resume skips its VLM call; changed pixels miss, outages are not cached, and cached major/blocker findings still enter the author repair. The screenshot remains required evidence and is not bypassed by this cache.

### Measured visual repair and native export

**Problem:** animation-relative screenshots can inspect the wrong video time;
an unverified slide repair can replace a valid page, and a partially exported
PPTX can appear successful while missing required objects.
**Decision:** motion QA samples absolute seconds of the declared render
duration with callbacks enabled, including finite-repeat animations and local
video footage (clip start/source offset respected). Missing timelines, failed
seeks, runtime errors and unavailable assets invalidate the evidence. Capture
uses one browser, at most 12 timepoints/eight videos, 9 million source/sheet
pixels, 16 MiB per screenshot and 1 MiB of composition HTML. Abort checks run
between samples; contact-sheet replacement is atomic.

Slide visual repairs seed from the current YAML. Candidates are parsed by
the same PPTD page parser, measured only on the affected page, rendered into
private scratch and reviewed again. A strict improvement in blocker/major
counts, judged on both renders side by side, is required (see the visual-QA
convergence record below). Changed decks receive a fresh coherence review; an outage
or increased whole-deck severity rolls the candidate batch back. Known
major/blocker findings block the visual stage. Optional review outages remain
explicit quality degradation. One versioned, digest-fenced recovery journal
restores original YAML/preview pairs before a restarted review. Backups are
capped at 192 MiB per job, 512 KiB per page and 16 MiB per preview; verified
completion, rollback and recovery reclaim only the transaction's scratch.

Every native PPTX export, including revisions, writes a private candidate,
rejects missing/failed objects, then checks ZIP/CRC, bounded safe XML, content
types, relationship targets, ordered slide/shape identity, native chart axes
and editable-object counts before atomically replacing the deliverable.
Package QA admits at most 256 MiB packed/512 MiB unpacked, 10,000 parts,
8 MiB per XML part and 32 MiB aggregate XML. It fetches no external links.
Native-package checks do not constitute PowerPoint/WPS rendering evidence.
On a 20-page/200-text-box synthetic deck, native export took 0.466 s and
package QA's median over five runs was 21.56 ms (52,692-byte package). These
changes add no resident worker or unbounded cache.

**Alternatives considered:** animation percentages were rejected because
timeline length differs from render duration; accepting a repair on successful
render alone was rejected because it proves neither improved layout nor
appearance; a browser-only or CRC-only export check misses native OOXML
relationship/chart defects. Office rendering remains separate validation.

### Native text fit and chart text colour

**Problem:** text boxes defaulted to a bare `<a:normAutofit/>`: PowerPoint and
WPS open it at 100% and refit only after an edit, while LibreOffice refits on
open, so every LibreOffice render hid overflow PowerPoint shows. Table cells
dropped their `fit`. Native charts never coloured their text, so Office's
default near-black labels vanished on dark decks while the HTML preview
(theme `$ink`) looked correct.
**Decision:** layout QA measures every text box at its authored size with
PowerPoint's reserve, so that size is the fitted size: the exporter writes
`noAutofit` by default, an explicit `fit: shrink` writes `normAutofit` with
its measured `fontScale` (100%), and table cells honour `fit`. Package QA
rejects a bare `normAutofit`. evaluations/slides_bench/ (retired to git history) renders
a forced-`noAutofit` copy with LibreOffice (PowerPoint's open-time view) and
reports text spans that leave their frame. Chart text colours come from
`pptd.readable_text_colors`, shared by preview and export: `$ink`/`$muted`
when they meet WCAG 4.5:1 against the colour behind the chart (topmost filled
shape under it, else the page background), otherwise the theme's opposite pole.
Line height exports as exact points (`spcPts` = multiplier x the paragraph's
largest run size): the preview's unitless CSS `line-height` multiplies the
font size, while PowerPoint's `spcPct` multiplies the font's own line (about
1.45 em for Noto Sans CJK), which put native lines up to ~0.65 em lower than
the measured preview.
**Alternatives considered:** computing a PowerPoint shrink scale per box
repeats a fit layout QA already guarantees and would still disagree with
LibreOffice, which ignores a stored `fontScale` (probe: 24 pt text drawn at
13 pt with `fontScale="100000"`); always using `$ink` for chart text fails on
a dark page inside a light theme.

### Visual-QA convergence: heading breaks, claim scope, paired repair verdicts, series colour

**Problem:** end-to-end decks from a 9 KB Chinese interview brief passed every
stage but visual QA, which refused each with 2-3 majors that one repair round
never cleared (2026-11-17). (1) CJK title breaks: the browser's word
dictionary splits unknown words (外|采, 复|算) into single characters and sees
`5 处` as two words, so the widow/split detector missed them, and it never
measured balance. No LLM rewrite can fix a break it cannot see.
(2) Overstated titles: the outline compresses the evidence into a key message
that becomes the title, dropping a baseline (+2.7% against which solver), a
scope (春节 for 春节前两周), turning before/after into cause, or changing an
attribution. The repair prompt then told the author to keep the judgment
sentence, so a claim finding could not be fixed. (3) Repairs were adopted
only when the candidate's independent review counted fewer majors than the
original's. Two samples report different problems of one page: a candidate
fixing the split title drew two scope findings the original also had, and
(0,1) -> (0,2) was rejected. (4) The first default chart series was
`$primary`, a slate at 1.35:1 on a dark theme's `$bg`.
**Decision:** (1) Layout QA plans each wrapped `$title` that contains CJK:
breaks after clause punctuation or before an opening bracket (not the
enumeration comma `、`), else between two dictionary words of two or more
characters. It picks the feasible set with the smallest widest line for the
same line count. `line_break_repairs` writes the plan as `<br/>`, so preview
and PPTX break in the same place whatever their font metrics. (2) Outline and
author prompts carry the scope rules (baseline, time window/sample,
before/after vs cause, attribution). The evidence outranks the planned key
message. The repair prompt rewrites disputed wording from the page evidence,
in the page language. (3) `visual_qa.qa_compare` judges every major/blocker
either review reported on the original and candidate renders together, in one
request. A candidate is adopted when it has fewer of them than the original,
and each later round must beat the previous adopted state. That strictly
decreasing chain of (blockers, majors) terminates without a round cap. An
incomplete verdict falls back to the review-vs-review comparison.
(4) `pptd.chart_series_palette` orders the theme cycle so colours reaching
WCAG 1.4.11 non-text contrast (3:1) on the chart's backdrop come first. The
preview and native export share it. LibreOffice render: 1.35:1 -> 9.07:1.
Two more defects surfaced on the same runs. Charts on one page that plot
the same series names share one value peak (`pptd.shared_value_max`): the
preview scales to it and the native value axis is fixed to the same range,
because two MAPE charts that each auto-scaled drew 19% longer than 31%.
An English deck's pages came back in Chinese: the English author prompt
carries Chinese format examples and never named the language. It now does,
and `author._validate_page_text(lang='en')` refuses Chinese the page
evidence does not quote. The language is the requested one, never guessed
from the title.
**Alternatives considered:** extending the word dictionary only moves the
miss to the next unknown word. Narrowing the box toward `text-wrap: balance`
still breaks inside words and does not survive PowerPoint's different
metrics. A fixed number of repair retries is a knob and still compares
samples. A tolerant score (accepting equal counts) adopts lateral changes and
can cycle. Dropping `$primary` from charts loses the theme's structural
colour on light decks, where it is the most legible.

### Author guidance and numeric fidelity

**Problem:** slicing general and scenario design guidance after concatenation
erased the entire scenario from bounded author/edit prompts. Chart validation
also treated small measurements as structural labels and lost numeric signs.
**Decision:** `design_bible_text` reserves part of the existing character budget
for each source, redistributes unused space, and marks clipped excerpts.
Chart series values always require matching page-brief/source numbers, including
zero, small integers, negatives, grouped thousands and scientific notation.
Author checkpoints invalidate their suffix when this evidence policy changes;
cached pages still pass current validation before reuse.
**Alternatives considered:** increasing every prompt would hide starvation and
grow all page calls; exempting page-count-sized values would still admit invented
experimental or career results. Numeric membership is a fidelity check, not proof
that the source establishes the claim, its unit, or its causal interpretation.
Verify `test_bible_prompt_budget` and `test_slide_evidence` alongside the
design-system and slide author/cache suites. No new retained files are added.

### Evidence-aware slide review and audience guidance

**Problem:** pixel-only review lacks the source needed to detect changed units,
overstated research conclusions or misattributed work. Subject keywords can also
misroute an engineering interview into a general technology presentation.
**Decision:** the existing outline/author/visual-review graph carries bounded
scenario guidance. `career-interview` owns two themes and a contribution-first
guide; academic guidance prioritizes source figures, experimental conditions,
uncertainty and limitations. Explicit interview/work-organization intent wins
the deterministic scenario hint; the outline model still selects the final
scenario. Supplied template requirements outrank aesthetic defaults.

Research/interview body-page evidence imagery must be supplied; absent originals
use native explanatory diagrams rather than generated research/work artifacts.
The shared reviewer receives a transient projection from
`packages/tofu-media-studio/`: effective owner-approved plan, user request and
page-local cited excerpts. Plan text is labeled as intent, not corroboration.
Deck contact-sheet review receives the story sequence. Original and repaired
pages use identical evidence context. The shared QA prompt, input digest and
dispatch use the same 12,000-character evidence ceiling, with explicit truncation.
Changed evidence invalidates cached reviews even when the pixels are identical;
outline/visual checkpoint versions invalidate dependent stage suffixes.
Known major/blocker findings still block publication, and unavailable reviewers
retain the existing explicit degraded-quality behavior.

**Alternatives considered:** a separate content-review agent/stage would duplicate
invocation, recovery and repair ownership; a screenshot-only critic cannot compare
sources; source-number matching alone cannot verify units, causality or personal
attribution. This is a model-assisted consistency review of supplied excerpts,
not verification of unseen original papers or PowerPoint/WPS rendering.
Evidence context adds no model calls or persisted files/fields: existing review
cache entries retain the same 64-hex input digest and bounded findings. Measure
prompt size separately from product quality; these tests do not establish a
blind preference win. Verify audience, evidence review/cache and repair suites
alongside shared visual-QA, design-system and production workflow contracts.

### Immutable font downloads

**Problem:** floating Fontsource `@latest` URLs drifted from audited hashes;
the academic `swiss-lab` theme consequently failed strict Noto Serif SC
embedding during a real export. **Decision:** pin the six Fontsource CDN
assets to exact releases (Noto 5.3.1, Liter/Oranienbaum 5.3.0), after verifying
WOFF2 parsing, weight, embedding permissions, CJK coverage where applicable,
byte size and SHA-256. Refresh the two changed Noto Serif pins; preserve hash
rejection and mandatory embedding. Fontsource's
[CDN contract](https://fontsource.org/docs/getting-started/cdn) recommends
immutable full-semver URLs.
**Alternatives considered:** accepting changed bytes silently weakens asset
integrity; substituting fonts hides a portable-export failure. Registry tests
reject floating Fontsource URLs, and the existing hash-rejection and strict
export tests remain required.

Measured source bytes on 2026-10-27: all six assets total 5,420,996 bytes;
the replaced Noto Serif pair totals 3,068,008 bytes, 3,200 more than before.
Existing content-addressed storage can retain both revisions; a populated
store gains at most that new pair's source bytes, excluding alias copies and
deck-local/embedded derivatives. This changes no retention owner or policy,
adds no resident worker, and never reclaims published deck assets.

### Chart geometry and label portability

**Problem:** horizontal previews reused chart width for category-row spacing,
clipping later values on wide plots. Chart labels also fell back to the host
font, and native chart-only decks escaped the used-font embedding check.
**Decision:** horizontal rows use the plot height and respect legend space;
legend placement accounts for full-width glyphs and anchors labels inside
the right edge instead of clipping Chinese units.
`pptd.chart_font_family` selects the canonical body face for SVG labels,
native chart text defaults (Latin, East Asian and complex scripts), and font
subsetting. Source category/series labels and the numeric alphabet needed by
Office-generated ticks enter the existing regular-font subset; missing fonts
still fail strict export. The existing chart data and native editability remain.
**Alternatives considered:** changing the sample to a column chart hides the
renderer defect; relying on installed CJK fonts leaves machine-dependent output.
Verify wide/tall and multi-series geometry, canonical label fonts, native XML,
chart-only missing-font rejection, and real browser samples. Package checks do
not replace Office rendering. No cache, worker or persisted metadata is added;
embedded glyphs follow existing chart text plus the fixed tick alphabet.
An inspected synthetic academic page with one chart and five text boxes embeds
120 glyphs in 27,504 font bytes (55,001-byte PPTX); the eight-text-box interview
sample embeds 124 glyphs in 28,968 font bytes (50,097-byte PPTX). Both pass real
Chromium layout/label containment and native-package checks. These samples do
not establish native Office rendering or model-generated deck quality.

### Imported slide templates

`POST /api/v4/slides/import-template` accepts an authenticated multipart PPTX
upload as `file`, with an optional `title`. The response includes
`template_id`, `title`, `theme`, `size`, `source_pages` and
`font_substitutions`. The native importer reads the slide list, dimensions,
palette and text styles, then resolves their fonts through the licensed
registry without downloading fonts. An unknown serif family falls back to
Noto Serif SC and other unknown families fall back to MiSans.

The source and normalized template record are published together under
`data/slides/templates/<template_id>`. The record carries the authenticated
owner and, when available, tenant. It reuses the imported palette and styles
without expanding the original deck's media into a second copy.

### Slide editor inventory

`GET /api/v4/slides/{task_id}/pages/{n}/elements` reads the selected page in
manifest order from the owner's persisted PPTD deck. Page numbers start at
one. The response contains deck dimensions and each editable element's ID,
type, bounds, text excerpt, style and source reference. Semantic components
expand through the shared PPTD renderer model. This read does not start the
browser or change the deck.

`GET /api/v4/slides/{task_id}/pages/{n}.html` renders the same owned page as
HTML for the editor iframe. It reads the current PPTD on each request, inlines
deck-local images and serves the canvas with private no-store caching. The
iframe keeps the same origin for editor DOM access. Its content policy blocks
scripts, forms and external resource loads.

`POST /api/v4/slides/{task_id}/pages/{n}/patch` applies the existing
deterministic patch operations to an owned deck on Linux. It serializes edits
for a deck, stages the source change, retained version snapshot, PNG preview
and validated editable PPTX, then publishes all of them together. A failed
preview or export leaves the previous generation in place. Decks requiring
embedded font export remain unavailable for this path. The receipt reports
`layout_checked: false` when no measured layout comparison runs.

### Slide motion

**Problem:** every exported slide got the same fade transition and nothing
else. A deck could not build an argument point by point, land its key
number, or show that two slides show the same object, so the PPTX carried
none of the pacing a presenter adds by hand. Decorative motion, such as
fly-ins, spins or random effects, would make decks worse, and some effects do
not survive PowerPoint, LibreOffice and WPS alike.
**Decision:** PPTD pages may declare an optional `motion` mapping chosen by
content purpose: `reveal` (ordered element or component targets, one click
per step, and one click per paragraph for a multi-paragraph text box),
`emphasize` (one element or component; a `metric` resolves to its value),
and `continues` (Morph from the previous page; an elementId shared by both
pages is the same object). `packages/tofu-media-studio/` owns validation and the only
OOXML mapping. The fixed effects are Fade entrance (preset 10), Pulse emphasis
(preset 26), the default fade transition, and Morph `byObject` inside
`mc:AlternateContent` with a fade Fallback. Shared objects are renamed
`!!<elementId>` on both slides. Every effect uses the PowerPoint built-in
preset with its default duration, so the deck stays editable in the
Animation pane. There is no per-page speed, effect-choice or delay field and
no setting. `validate_deck` (and therefore the author's page gate) reports
unknown keys, unknown targets, double reveals and bad types. `continues` on
the first page is a no-op, because pages are authored one at a time.
`pptx_qa` treats the Morph `AlternateContent` as the transition slot when it
checks `CT_Slide` order, refuses a second transition, and refuses animation or
build targets that name no shape. Previews render a page's final build state.
**Alternatives considered:** free-form effect names or OOXML passthrough
(decorative effects and viewer-specific breakage come back, and the model
would tune timing); a deck-level "animation style" setting (a knob with no
content purpose); duplicating slides to fake builds (breaks speaker notes,
editability and page counts); Morph without a Fallback (readers without
`p159`, such as LibreOffice and PowerPoint 2016 MSI, would get no transition).
Research, viewer behaviour and evidence: [`SLIDE_MOTION.md`](../SLIDE_MOTION.md).
Verify with the owning crate's test suite; its LibreOffice import test
runs when `soffice` is on `PATH`. Keynote, WPS and real PowerPoint
playback are unverified.

### Content grounding and delivery (slides benchmark)

Measured by the blind benchmark in [`SLIDES_BENCHMARK.md`](../SLIDES_BENCHMARK.md)
(Tofu vs PPTAgent and SlideDeck AI on the same six documents).

**Problem:** with caller-supplied material, research still ran on the topic
and the material reached page authors only as one raw blob, so pages drifted
to generic headings and derived numbers (13.7 numbers per baseline deck not
in the source, against 0.17 for PPTAgent). A forced layout-variety rule made
outlines invent decorative charts and diagrams. Separately, every Tofu deck
(6/6) was refused at the `layout_qa` gate, so nothing was delivered even
though the judge scored the refused decks above both competitors.
**Decision:** supplied material is the evidence authority: it becomes
verbatim units `[M#]` (`material`), the outline must cite them on every
content page, and each page author receives its cited units verbatim with
qualifiers kept. Outline and author prompts require assertion titles carrying
the decisive number, one point per page, charts only for comparable numbers,
and, for interviews, own decisions separated from team results. The author
gate rejects visible numbers absent from the deck's evidence and text below
the projection legibility floor. Layout QA measures line boxes, not font
content areas: a half-leading deficit is neither overflow nor collision,
while the PowerPoint reserve stays measured from the content area (repairs:
"Layout repair to a fixed point" below). Native charts
write `c:invertIfNegative=0`, without which LibreOffice draws negative bars
as their absolute value.
**Alternatives considered:** a pixel tolerance on overflow (a tuning knob that
also hides real overflow); dropping the zero-finding gate (ships clipped
text); keeping web research beside the material (dilutes the authority with
unsourced cards); keeping the variety rule (judges penalised decorative
figures with no data).
Verify with the owning crate's test suite and
the owning crate's test suite.

### Layout repair to a fixed point

**Problem:** after the measurement fixes, every benchmark deck still had 1-5
real overflows at the zero-finding `layout_qa` gate and none shipped. Three
mechanisms left them in place: box growth was computed from the line-box
overflow while the gate measures the PowerPoint reserve from the content
area (grown boxes landed under a pixel short); a bottom-anchored box keeps
its text glued to its lower edge, so no height adds clearance below it; and
the author repair prompt forbade changing copy and received only a bare
message, while the legibility floor forbids smaller type, leaving genuinely
long copy with no legal move. Authors also shrank type below the floor to
cram dense pages, failing the author gate outright.
**Decision:** findings carry the measured geometry (`lines`,
`contentBottom`, `reserve` per text). `layout_qa.relayout_repairs` fits a
box exactly for its anchor (top extends down, middle around its centre,
bottom re-anchors at the text's first line so the text does not move) and
clears a collision by moving either text past the other's last line plus
reserve; `_relayout_pages` measures both collision variants and keeps the
better. What geometry cannot fix (an unbreakable run, copy longer than its
space) goes to the page author with `findings_text`'s measured budget (box
height, needed height, the character count that fits) and permission to
move boxes into empty space or cut copy; `author._claim_number_findings`
rejects a repair that drops a number of the page title's claim. The stage
loops (re-layout, else tighten) keeping only page changes that lower that
page's finding count, so it ends at zero findings or when a round keeps
nothing. Authored type below the floor is lifted to it
(`_raise_to_legibility_floor`), turning density into an overflow this loop
repairs; visual-repair candidates get the same exact re-layout before
judgement (`_relaid_out_candidate`). The gate predicate is unchanged.
**Alternatives considered:** a pixel tolerance or fewer reserve pixels
(hides real overflow, and is a knob); shrinking type to fit (illegible when
projected; the floor exists for this); a padding margin on grown boxes (a
knob; the exact fit is tested to pass the gate with one pixel less
failing); splitting an overfull page into two (changes page count, every
later page index, briefs and page counters after authoring; not built,
because measured tightening cleared every overfull page it was given on the
benchmark, see [`SLIDES_BENCHMARK.md`](../SLIDES_BENCHMARK.md)). A reply cut off
by the output budget (`finish_reason == 'length'`) is an author finding: it
can still parse and would ship a page missing its last elements.
Verify with the owning crate's test suite.

### Visual review on reasoning models

**Problem:** with layout repaired, the shared visual review
(packages/tofu-core-utils/src/design_sys, also motion video's) was the main delivery
loss: 5-10 of its replies per gpt-5.5 deck were empty. It asked for a fixed
1,500 output tokens while the model reasons at its declared default effort
(medium), and that allowance covers reasoning plus reply: one page spent all
1,500 on reasoning (`finish_reason == 'length'`, no content). Unreviewed pages
still shipped, but a visual-repair candidate is adopted only after a clean
re-review, so repairs were rejected and their findings blocked export. One
recurring refusal was a rule bug: the reviewer compared a page's `02 / 12`
pagination with the source document's own page count.
**Decision:** `dispatch_chat(max_tokens=None)` asks for the selected route's
output limit (`lib.model_info.route_output_limit`: the logical Model's
maintained family ceiling narrowed by the Deployment's declared and learned
limits), resolved per attempt; visual QA uses it and has no budget of its
own (its parameter and the 4,096 ceiling are deleted; the cache input
version records the change). A reply cut off with no verdict is reported as
a budget outage, never as findings. The slide review context carries
`deck_page_count` and says page markers number this deck; source-fidelity
checks of real claims are unchanged. Live, the review of one page used
516-1,312 completion tokens (up to 1,034 of them reasoning).
Once every page was actually reviewed, the refusals exposed three more rule
bugs and one missing repair:
- The deck contact sheet (pages at about a quarter of their size) drew
  major `typography` findings for small, dense text on every benchmark
  deck, although the same pages passed their full-size reviews. Its
  context now scopes it to deck-level properties (coherence, repetition,
  argument flow, cross-page claims). Legibility stays judged per page at
  full size and by the author gate's legibility floor.
- The reviewer saw only a page's cited excerpts, while the author gate
  admits any number stated anywhere in the deck evidence. It refused a true
  1.96% (paper abstract) against a cited 1.97 (table). For each other
  visible number, the page review now also receives the first evidence unit
  stating it.
- The reviewer read decimals off downscaled pixels as missing ("1.15" as
  "115") and then refused the arithmetic it had misread. The page review
  now also receives the page's authored visible text, to read numbers and
  wording from; a mark not legible in the image is still a legibility
  defect (`recipe._page_review_evidence` builds both).
- After page repairs, a deck re-review that drew one new coherence finding
  rolled back every verified page fix. Repairs are now kept when deck plus
  pages strictly improve. That is still strict like each page, so a page
  fix exactly offset by a new coherence finding still rolls back, and any
  remaining finding still blocks export.
- Bad line breaks were the most frequent residual refusal, and LLM repair
  often traded one for another: widows (a paragraph whose last line holds
  one word) and, in CJK titles, words split across lines (严/格, 实/验化管理).
  Words come from the browser's `Intl.Segmenter`. Layout QA reports both
  as advisory `line_breaks`, never gate findings. The layout stage and
  visual-repair candidates narrow the box at its alignment edge
  (`layout_qa.line_break_repairs`) to the widest text width at which the
  line count holds with no widow and no split. That width is measured
  pixel by pixel down to the browser's `text-wrap: balance` width; failing
  that, a widow alone takes the balanced width. A change is kept only when
  defects drop and layout findings do not rise. Painted or justified text
  is left to the author.
- Text running past the card it sits in was refused by the reviewer, and
  the collision repair had itself moved text out of its card, because
  layout QA never saw containers. `text_outside_container` is now a layout
  finding: the container is the innermost shape painted below the text
  that spans its first line and holds its top. An accent bar beside a
  heading never qualifies. On 18 benchmark decks it found 7 cases (three
  were the reviewer's refusals) and no false positives. Strokes through
  text are measured on glyph ink (next section).
- `muted` (the 14px caption colour) was below WCAG AA 4.5:1 against the
  background in ten themes (swiss-lab 3.16:1), a recurring contrast
  refusal. Each failing `muted` moves toward its theme's ink just far
  enough; the owning crate's test suite pins 4.5:1 for `ink` and
  `muted` in every theme. Themes are shared, so motion video captions
  improve too.

Each visual repair adoption, rejection reason and rollback is logged
(`[Slides:qa]`), since a refused deck keeps no visual-QA artifact.
**Alternatives considered:** a larger fixed review budget (a knob that the
next model's reasoning outgrows); lowering reasoning effort for review
(weakens the check the gate relies on and still leaves a guessed reply
size); retrying an empty reply (a retry count, and the same budget fails
again); counting unreviewed pages as clean (hides the outage); a widow
gate finding (stricter than the review it duplicates, and CJK words
without a dictionary cannot all be repaired by geometry); CSS
`text-wrap: balance` in the preview only (the export would not follow, so
the review would judge a page the user never receives); requiring two
reviews to agree before any finding is acted on (halves the findings that
drive repairs; the reproduction rule below applies only to a refusal).
Verify with `tests/::TestReasoningOutputAllowance`,
the owning crate's test suite and
the owning crate's test suite (widow cases run real Chromium).

### Drawn geometry, fact-keeping repairs and reproducible refusals

**Problem:** with every page reviewed, the remaining refusals were real
defects in what the author drew: a rule or ring stroked through text, dots
and leader lines placed over a native chart's points, hand-sketched curves
whose smoothing put the peak beside its marker, pale text on light
backgrounds. The reviewer found them only sometimes, and a refused deck
replayed unchanged shipped 3 of 7 times, so single samples decided
delivery. A visual repair once replaced a cited counter-example (three numbers)
while fixing a title. An earlier crossing check
measured font content areas, whose empty space above and below the glyphs
made every rule placed beside a line a hit, and it was dropped.
**Decision:**
- Layout QA measures drawn geometry in the preview's own DOM.
  - Each shape and line outline is sampled along its SVG path, one sample
    per rendered pixel. Text is measured as glyph ink, which canvas
    `measureText` gives about each run's baseline.
  - `stroke_through_text`: a stroke, or the edge of a fill painted over
    the text or opaque beneath it, runs through a glyph line. The text's
    own card is left to `text_outside_container`.
  - `graphic_over_chart`: a shape or line painted over a chart. PowerPoint
    and LibreOffice lay out the plot area themselves, so an overlay cannot
    land on a data point in every rendering.
  - `sketched_plot`: a line of three or more points with a slanted segment
    and no arrowhead plots a shape without values.
  - `arrow_to_nothing`: along its own direction, an arrowhead reaches no
    other element within one arrowhead length (`render_html.ARROWHEAD_LENGTH`
    stroke widths). A panel holding the whole arrow is its background, not
    a target.
  - `text_contrast`: a text box's own colour is below the WCAG 1.4.3
    minimum (4.5:1, or 3:1 for large text) on the solid colour it sits on.
    Inline emphasis colours are theme accents and are left to the theme
    palette.
- `relayout_repairs` fixes what geometry can, and the existing measured
  loop keeps a change only when it lowers the page's findings.
  - A straight rule moves to the nearer edge of the text's line boxes. A
    tick or leader that ends inside the text moves along itself.
  - Low-contrast box text takes `$ink`, or `$bg` on a dark fill. Both
    variants are measured.
  - Anything else goes to the author with an instruction. The author prompt
    also states the chart, sketch and crossing rules.
- Every repair keeps the page's facts. A layout tightening or visual
  repair candidate that drops a number the seed page showed is rejected,
  unless the repair's feedback names that number
  (`recipe._dropped_numbers`).
- A refusal must reproduce. When the visual review would refuse, each
  refusing review (page or deck sheet) runs once more on the identical,
  uncached input. Its findings stand unless that independent review reports
  the input clean; an unreadable confirmation never clears a finding. Clean
  decks cost no extra review, and repairs still act on the first sample.
**Alternatives considered:**
- A pixel tolerance for strokes near text: a knob, and the ink measurement
  removes the false hits it would hide.
- Deleting rules that cross text: loses the separator, where moving it
  keeps the design.
- Extending a short arrow along itself to the first element it reaches:
  measured on the benchmark, it ran one arrow 330px into the wrong list
  item. Where an arrow points is the author's meaning, so the author fixes
  it.
- Majority voting over N reviews: N is a knob, and it costs N reviews on
  every page.
- Pinning sampling (temperature or seed): not a determinism guarantee the
  provider contract for reasoning models makes, so the variance would
  remain, unmeasured.
- Accepting reviewer findings only for categories layout QA cannot
  measure: discards real findings that layout QA misses.

Results: [`SLIDES_BENCHMARK.md`](../SLIDES_BENCHMARK.md), "Drawn geometry
and reproducible refusals". Verify with
the owning crate's test suite and
the owning crate's test suite.

### Source coverage at the outline and authoring stage

**Problem:** blind content scores trailed the previous accepted decks by
0.15, concentrated in one paper deck that described its main figure in
words and left out a whole experiment's numbers. Two causes: the material
contract cut every document at 20,000 characters, so a 65,000-character
paper reached the deck without its later experiments and appendix tables
(the judge and the competitor arms read all of it); and nothing compared
the outline with what the source actually reports, so an outline could
skip a headline result, or present a figure with none of its values, and
the page author had nothing to show but a description.
**Decision:**
- Material is taken whole (`normalise_slide_material` has no character
  cap). Its bound is the model's context window, which dispatch prompt
  admission enforces.
- Caption lines (`Figure 5:`, `Table 1.`, `图 3：`) start their own evidence
  unit, so a figure is citable in PDF text that has no blank lines.
- `coverage.figure_index` (zero LLM) lists every captioned figure or table
  with the units that name it and state measured values (percentages or
  numbers with a fraction; a version joined by a hyphen, such as GPT-3.5,
  is not a value). One inventory call per outline stage lists the
  source's headline results with their units and numbers, most important
  first and no more than the deck has content pages
  (`content_page_capacity`: the requested page count less the cover and
  final page the outline contract requires, one claim per page);
  `parse_inventory` keeps only existing units and numbers written in them.
  An uncapped inventory listed 25-47 results for the 9-12 page private
  decks; carrying them all crammed several results onto each page and
  the blind judge's layout score fell (cov2: visual -0.29 against the
  previous decks, 95% CI -0.50 to -0.08).
- `coverage.assign_coverage` is part of the outline gate. A result is
  carried by a page whose brief cites one of the result's own units and
  states one of its numbers written there (a qualitative result: cites one
  of its units). Matching against any cited material was measured to fail:
  a page sharing a small integer with ten other results was assigned all
  of them, and its author could not show them. Each result is held to one
  page, the one presenting it (a content page over the closing summary,
  then the page stating most of its numbers). A page whose brief names a
  figure with values must carry one of them.
  Each candidate with gaps gets one revision naming every gap, and is
  then judged by the same gate; a gap left after that rejects it, and the
  stage retry sees the gaps as feedback.
- Each page brief carries the results and figures assigned to it. The
  author prompt names them, and the author gate rejects a page, or a
  repair of it, that shows none of an assigned entry's numbers in text,
  table cells or chart values (`author._coverage_findings`). Inventory ids
  are written `[H#]` and stripped from author input like `[M#]`, so they
  never reach a slide.
- Pages that now plot a figure's values exposed preview defects the
  review refused: a multi-series legend ran off the chart's left edge in
  one row, line charts had no category labels, and bar categories sat at
  the far right, away from their bars. The preview now wraps the legend
  inside the chart, labels line categories, and puts bar categories on
  the left axis, as the native chart does. A table whose rendered rows run
  past its box (they painted over a footnote) is a layout finding,
  `table_overflow`, and so is text painted across a table's rendered
  rows (`text_table_collision`); both go to the author like text
  overflow. Two series of one chart in the same colour (an explicit
  repeat, or a fifth uncoloured series wrapping the four-colour palette)
  are an author finding: the legend cannot map them.
**Alternatives considered:**
- A larger character cap: still a knob, and any value cuts some paper.
- Summarising long material before the outline: replaces the verbatim
  values the grounding checks rely on with paraphrase.
- Requiring every captioned figure on some page: appendix token-count
  tables are not results, and a fixed share of figures would be a knob;
  the inventory names what the source presents as results, and a figure
  is held to its values only where the deck presents it.
- Deterministic headline detection (abstract sentences with numbers):
  misses results stated only in the results section or in a figure, and
  write-ups without an abstract.
- A fixed cap on inventory entries: a knob. The bound used is the deck's
  own content-page count, which the request sets.
Verify with the owning crate's test suite and
the owning crate's test suite.

## Headless deliverable launch contract

**Problem.** Outside Chat, every non-coding deliverable had its own launcher
and failure semantics. Audit (2026-11-18):

| Deliverable | Launch path before | Shared with |
|---|---|---|
| Slides (PPT) | evaluations/slides_bench/ (retired to git history) + `run_arm_all.sh`; renderer proven only at the render stage | `llm_bridge` endpoint route |
| Paper / resume | `scripts/ run`; missing toolchain surfaced mid-run as a traceback (exit 1) | `llm_bridge` endpoint route |
| Motion video | Chat tool / HTTP → `packages/tofu-media-studio/::start_motion_video` (owner-bound TaskRuntime job in a server process) | production runtime |
| Research | Chat/HTTP → `packages/tofu-research/::start_research_action` (owner-bound TaskRuntime, versioned program CAS) | production runtime |

No path checked input presence, output writability on the real filesystem or
renderer availability before spending model calls, and none reported
setup/infra failures distinctly from a gate refusal.

**Decision.** One declared contract (`contracts/deliverable_launch_v1.schema.json`)
and one entry point, `deliverable_launch.launch`, used by
`scripts/ run` and `run_tofu`. The documented
deliverable-run wrapper script is not present in this checkout; callers use
`deliverable_launch.launch` directly. The contract declares kind, input files, output directory,
model name and routing endpoint, budget (`deadline_s`), owner and extra
required tools. `load_contract` requires an exact integer `schema_version: 1`
(not a boolean, float or string) and an exact, case-sensitive string kind
(`slides` or `document`). Missing, malformed and unsupported kinds/versions
raise the existing field-specific `ContractError` (`ValueError`), which the
CLI's validation catch reports as `setup_error` before preflight or execution.
The inert public JSON regression suite is
the owning crate's test suite; it can run directly
with `python -m unittest` using a disposable `TOFU_DATA_DIR`, without invoking
preflight, recipes or the CLI. Each kind calls its recipe's existing public entry point
(`build_deck_from_topic`, `run_document_pipeline`); no model loop, stage graph
or quality rule moves. Preflight runs, in order, input checks (present,
readable, non-empty; for documents also the brief, dossier/draft and files the
brief names), a write probe on every output folder (create, fsync, rename,
unlink on the target filesystem; documents also probe the brief's
`output_dir` beside the inputs), declared tools, and the kind's renderer probe
from its owner (`packages/tofu-media-studio/` Chromium smoke launch;
`packages/tofu-paper/`). The model route is a caller port
installed only after preflight passes, so a failing preflight makes no model
request. `budget.deadline_s` is a caller-declared deadline that sets the
recipe's abort event; it is observed at the recipe's abort checks.

Outcomes, recorded in `<output_dir>/launch_result.json`:

| Outcome | Meaning | Measured? | CLI exit |
|---|---|---|---|
| `scored` | recipe reached its own verdict; `delivered` false carries the refusing stage and errors | yes | 0 delivered / 2 refused |
| `timeout` | `deadline_s` expired | yes | 2 |
| `harness_error` | unclassified exception (a defect, never excluded as infra) | yes | 2 |
| `setup_error` | declared prerequisite missing/unusable: input absent/empty, permission or not-a-directory, tool/renderer not installed, malformed contract | no | 1 |
| `infra_error` | environment failed under a valid contract: storage `EIO`/`EDQUOT`/`ENOSPC`/`ESTALE`/`ENOTCONN`/remote I/O, renderer installed but failing to launch, model endpoint unavailable after the bridge's retries (`ModelEndpointUnavailable`) | no | 1 |

The first two columns mirror Paper B's scored/timeout/setup/infra split and
the Terminal-Bench runner's measured vs `infra_error` phases. Infra detection
walks the exception cause chain, so `StageFailed` now keeps the last attempt's
exception as `__cause__`, and the slide outline stage chains the last
candidate's exception when every candidate failed by exception (a gate
rejection among them keeps it a measured refusal).

**Alternatives rejected.** A new task engine or headless agent loop for
deliverables (principle 4: modes vary policy, not loops). Per-kind preflight
scripts (the drift this replaces). Probing the model endpoint during preflight
(it would be a request; endpoint failure is attributed at run time instead).
Treating every exception as `infra_error` (hides harness defects from the
denominator).

**Gaps.** Video and research are not launchable kinds: both start owner-bound
TaskRuntime jobs that need the server's storage authority and settle through
the task stream, so a CLI process cannot run them in-process the way slides
and documents do. Porting them means launching through the server's task API,
which is new work. The document pipeline's `research` subcommand (survey and
ideate stages, owned by the research Worker's change) is the natural third
kind once it lands. Scenario quality evaluation for creative and research
deliverables stays with those owners; this contract only owns launch,
preflight and outcome attribution. The deadline is cooperative: a single
long model call is not interrupted. The standalone launcher exposes no external
cancel handle: its abort event is private to the call. Command Stop remains
owned by the common process runner; it is not a durable recipe-cancellation
receipt. At return, the shared outcome boundary compares the monotonic clock
with the explicit deadline even when the recipe never polled abort: a late
return is `timeout`, `delivered: false`, with `artifact`, `partial_artifact`
and `summary` retained for recovery. This classifies completion honestly but
does not forcibly interrupt running work. The existing deadline timer is
cancelled on settlement; no additional timer or execution loop is introduced.

The repository declares its persistent TeX and Poppler paths in
`tofu.toolchains.json`, consumed by the existing project toolchain owner;
there is no per-task install or environment shell script. The real-renderer
specification `test_document_real_renderer_and_delivery` uses isolated inputs
and output, stubs only model/retrieval replies, compiles with the actual TeX
installation, checks readable non-empty PDF bytes and the publication manifest.
It skips explicitly when the declared TeX dependencies are unavailable; the
model-free failure fixtures remain runnable without them. PPTX export is
exercised by `test_slides_normal_path_delivers_through_the_launcher` (browser
preview and model replies substituted, native PPTX export real).

Specification: the owning crate's test suite (injected
missing-artifact, empty-artifact, unwritable-path, storage-fault,
missing-renderer and missing-tool fixtures with no model request; slides and
document normal paths through the real stage graphs; timeout, endpoint-outage
and harness-error attribution; the three ported CLIs).

## Stage contract

A `Stage` declares:

- a stable semantic name;
- `run(context) -> artifact`;
- an optional deterministic `gate(context, artifact) -> errors`;
- a bounded retry count;
- whether it is resumable;
- an optional freshness TTL and semantic checkpoint version.

When a stage is absent, stale, version-mismatched, corrupt, or fails its gate, that stage and its dependent suffix are recomputed. Upstream checkpoints that remain valid are preserved. Cancellation is checked between stages and inside long-running capability operations.

`run_independent_stages` is reserved for siblings that read frozen upstream
inputs and never one another. Every eligible sibling starts on demand, and each
passing result commits on the caller thread. The legacy `max_workers` argument
sizes idle reuse only. Failure/abort stops further submission, cancels unstarted
work and drains running siblings; passing checkpoints remain reusable. A failed
checkpoint cannot reappear in a later sibling commit. Research queries use the
same owned executor. User authorization budgets, quality gates and genuine
thread-start failures retain their classified errors.

Problem: checkpoint version/TTL alone accepted deleted or invalid output files,
and a final-stage Stop could still publish success. Decision: run the same
deterministic gate before reusing each serial or independent checkpoint, and
observe cancellation after production and validation. A known gate rejection
invalidates that stage and its dependents. A validator exception preserves the
checkpoint and reports unavailable verification without replaying its producer.
Alternatives: trusting cached success loses artifact evidence; treating an I/O
failure as invalid content can duplicate expensive or external work. This adds
no checkpoint fields or durable rows. Fault specifications:
the owning crate's test suite.

Problem: a worker-count window queued independent sections and made progress
depend on unrelated siblings. Decision: reuse the shared demand executor,
with live pool snapshots aggregated until physical retirement and no per-job
metric labels. Alternatives: larger windows still queue, detached workers lose
checkpoint/cleanup ownership, and ignoring errors loses recovery evidence.
The standalone 64-stage rendezvous completed 64 caller-thread checkpoints in
51.97 ms with idle hint 1 and no retained threads. This measures acceptance and
cleanup, not provider throughput or whole-process RSS. Concurrent-pool and
fault-injection tests also verify observation retirement and recovery.

## Capability boundary

The substrate contains a primitive only when multiple independent recipes need the same semantics. It does not own:

- video timelines, scene authoring, rendering, subtitles, or muxing;
- slide layout or deck rendering;
- podcast script, TTS, or audio joining rules;
- long-form outline, prose, or document export rules;
- capability-specific binary formats or user-facing artifact projections.

Sharing a filename or similar code shape is not enough to move behavior into the substrate. The shared contract must have the same lifecycle, failure, and recovery semantics.

## User experience and failure semantics

- An explicit `workUnitRef` renders a visible deliverable card outside settled
  chat Process and model-round disclosures. Its production steps and original
  request remain inspectable inside the card. Slides and video share the same
  TypeScript owner, `frontend/src/conversation/ui/work-unit/`; the retained
  `ui/workunit_tracker.js` supplies application ports only.
- A pending outline/storyboard review is the first actionable content. Polling
  preserves that guidance identity's draft, cursor and focus; duplicate cards
  share a single submission. An accepted response/stop request never settles
  the task locally. Read errors retain the last confirmed state with retry.
- Preview selection addresses the exact page/scene; AI change requests append
  to the existing composer draft without sending. Published video playback and
  scene reads start on explicit intent. Re-render acceptance exposes its child
  task, with parent refresh only after authoritative child settlement.
- Repeating an identical request joins visible in-flight work instead of silently spending twice.
- Progress is expressed as stable task events and semantic stages, not a fabricated timer.
- Abort prevents later callbacks from publishing or changing terminal state.
- A gate failure reports the stage and actionable findings; partial output is retained for diagnosis/resume but never presented as the finished product.
- A restart resumes from durable manifests/checkpoints when the capability declares recovery; it never claims process-memory work survived.
- A finished artifact stays revisable after a restart: scene revision (regen/edit) and page preview/file serving resolve their parent job from the same durable manifest anchor when the live runtime no longer holds it.
- `POST /api/v4/motion/videos` uses the native motion worker for timed captions,
  storyboard files and model-authored topics. The media owner verifies clips
  and the assembled film before publishing `final.mp4` and the terminal
  manifest. The worker uses the saved audio plan, subtitle style and timing
  contracts. It records a degraded artifact when requested speech synthesis is
  unavailable. Explicit file inputs require the authenticated admin scope.
- The Rust scene revision owner in `tofu-media-studio` renders one scene in a
  private directory, rebuilds the film with the saved transitions, and uses the
  published soundtrack and subtitle settings. It verifies the replacement film
  before moving it into place. Scene composition, snapshot index, clips, and
  film share a recovery receipt and the per-film subtitle publication lock.
  A concurrent publication changes the source digests and makes the stale
  attempt fail before replacement. The next revision replays a pending receipt.
  The publisher flushes staged directory links once before attaching the
  receipt. Recovery verifies every replacement before changing files, then
  flushes each affected destination and staging directory once before
  retiring the receipt. An earlier rename found during recovery still needs
  those directory barriers. A flush failure leaves the journal available to
  resume safely.
  Native HTTP regen, composition rewrite, and revert return a task receipt
  and use the same owner-scoped polling and cancellation as subtitle revision.
  A rewrite resolves the film's saved model, or the server default when the
  film has none, through the owner's model-routing authority. It snapshots the
  previous composition in the legacy scene history format at publication. An
  unchanged author response settles with `applied: false` and creates no
  snapshot. The revision owner rejects linked job directories.
  Narration edits synthesize the selected line through the owner's speech route,
  reuse the other lines and original visual master, and publish the soundtrack,
  captions, and film together. Asset swap supports stock, owner-configured image
  generation, and configured text-to-video. It preserves the prior asset for
  version restore and saves provider attribution beside the replacement.
- Conversational edits are bounded revisions, not silent regeneration: an instruction-driven rewrite seeds from the current artifact, a deterministic no-regression commit keeps the better of old/new, and an unchanged result finishes honestly (`applied: false`) instead of burning a re-render.
- Deterministic revision owns field-level changes: `patch_slides` / `restyle_slides` / `set_narration` run zero-LLM ops with validation + rollback, the LLM rewrite stays the fallback for structural changes, every edit step snapshots for `revert_*`, and a deck whose requester asked to review its outline (`review_outline`) pauses once at the outline gate (`pendingGate` in the workUnit projection) answered through the shared human-response endpoint. The in-chat editor overlay (`openSlidesEditor`) and the chat tool call the SAME patch engine — three owner-scoped endpoints (`pages/<n>.html` / `pages/<n>/elements` / `pages/<n>/patch`) are its HTTP shape. The chat revision tools (`edit_slides` / `patch_slides` / `restyle_slides` / `revert_slides`) share one handler resolver that applies those endpoints' ownership checks under the calling task's owner (live record via `get_owned`, else the job manifest's `user_id`); another principal's deck settles a typed `deck_not_owned` result before any snapshot, edit or version listing, and an id naming no deck stays "no deck found". Unlike the endpoints' existence-hiding 404, the refusal is explicit so the model and logs record an authorization decision; per-tool caller-side checks were rejected because four copies drift.
- Motion revision adds three deterministic ops beyond scene rewrite: `set_narration` (TTS must fit the frozen frame), `set_subtitle_style` (job-level, persisted to `subtitle_style.json` so every later re-burn honors it), and `swap_asset` (stock / generated / text-to-video clip — a stock miss for a video-kind query tries ONE bounded t2v clip before becoming a finding, configured via `TOFU_T2V_*`). Chat-initiated films pause once at a storyboard gate whose decision persists (`storyboard_gate.json`), so a crash-respawned job never re-asks.
- Missing artifact bytes, malformed manifests, and corrupt checkpoints are explicit failures, not empty success responses.

Problem: a background producer was presented as a finished, collapsed tool
receipt, obscuring both human decisions and the evolving artifact. Decision:
keep one durable acceptance card and project the existing WorkUnit into it;
place partial/failed quality evidence next to previews and retain the common
task/human-response/edit endpoints. Alternatives rejected: exposing the raw
workflow as the primary UI; adding a separate execution or frontend lifecycle;
opening a separate app for every producer.

Mounted resource ownership: duplicate cards coalesce reads by task and owner;
only live mounted work polls (adaptive 2–5 seconds), and a hidden tab pauses
polling. Terminal work has no poll timer. One demand-scoped observer ignores
ordinary token/progress mutations and retires with the final mounted card;
videos release their source when removed. Focused tests measure three mounted
copies as one read, no additional reads over ten simulated terminal seconds,
and zero retained task/view/request/timer/observer owners after removal.
This measures UI residency and request counts, not provider throughput or RSS.

## Invariants

- One shared stage implementation and one long-job lifecycle implementation.
- Dedup claim/create/register is atomic with respect to competing submissions.
- Dedup retention follows the resolved task-registry target unless a recipe lowers it; it cannot re-widen the shared policy, while active keys may exceed the target and are never evicted merely to satisfy it.
- Checkpoints are atomic, complete, JSON-serializable semantic boundaries.
- A changed upstream contract invalidates its dependent checkpoint suffix.
- Generic task routes discover runtimes by their declared `kind`; route code does not maintain a parallel hard-coded lifecycle.
- Runtime discovery does not initialize recipe, render, research, or recovery modules.
- Owner identity and artifact provenance survive every handoff.
- Recipe-specific quality rules do not leak into the horizontal substrate.

## Change routing

| Change | Start here | Verify |
|---|---|---|
| Stage/recovery semantics | `packages/tofu-media-studio/` | resume, suffix invalidation, gate, abort |
| Dedup/retention/task lifecycle | `packages/tofu-media-studio/` | concurrent claim, terminal pruning, restored identity and owner checks |
| Restart behavior | `packages/tofu-media-studio/` | corrupt manifest, idempotent rescan, respawn failure |
| Shared content contracts | `contracts`, `research` | every consuming recipe and finite validation |
| One media recipe | its capability package | quality gate, artifact publication, task settlement |
| Generic task projection | `packages/tofu-front-rs/host/src/routes/` | discovery, events, stream, abort |
| Deliverable card and revision intents | `frontend/src/conversation/ui/work-unit/` | draft retention, authoritative settlement, owner fencing, mounted teardown, browser layouts |

## Test map

> Historical Python verification command (retired 2026-12-04).
> Use the owning crate's `cargo test` command from `PACKAGE_MAP.md`.

Stage runners accept caller-declared `abort_exceptions` and propagate them
unchanged. Research supplies the shared `AbortedError`, including model budget
admission denial; the capability-neutral substrate imports no model code. Problem: generic stage retries caught a policy stop
and retried it, finally replacing its typed cause with `StageFailed`. Decision:
stop serial retries and queued sibling admission on a typed abort, retaining
completed checkpoints and joining already admitted siblings. Alternative
rejected: treating policy refusal as a transient provider error. Ordinary
exceptions and quality-gate failures keep their bounded retry policy. Verify
the owning crate's test suite and the substrate suite.

Restored job claims use the same atomic identity lock as ordinary starts. A live
job with that identity joins only for its exact owner; unrelated live registry
counts do not refuse recovery. Worker-start failures and durable publication
failures remain actual task errors.


Media worker admission — Problem: fixed page/scene/TTS/render windows queued independent work, and failed dependency prewarm serialized entire scenes. Decision: `concurrency.owned_results` submits on demand, yields ready outcomes for caller-owned adoption, cancels unstarted work after an observed stop, and joins published work even when the consumer raises. Asset failures remain findings; quality, rollback, owner routing and byte validation remain. Alternatives: larger windows retain waiting; detached results lose cleanup; parallel shared-file writes can expose partial fonts/craft. Destination-owned install locks preserve those writes without a task-count gate. Measurement: 64 jobs with idle hint 1 settled in 17.83 ms with zero retained threads. Four real Chromium jobs overlapped with idle hint 1, verified PNG pixels and closed all live owned processes in 1194.63 ms. Their sampled summed process RSS was 1,841,147,904 bytes (shared pages counted in each process); this is acceptance/cleanup evidence, not a throughput or memory-bound claim.

Research/paper worker admission — Problem: local judge/chunk/segment windows and serial cache warm-up delayed independent work. Decision: evaluation, idea scoring, terminology chunks and podcast TTS use joined demand delivery; each job receives its own copied caller context so budgets, affinity and attribution remain shared without child context mutations leaking back. Results retain input order and authorized model reservations remain atomic. The obsolete `TOFU_PRODUCTION_LLM_FANOUT` knob and generated defaults are removed. Alternatives: larger quotas retain waiting; a shared mutable Context cannot run concurrently; dropping authorization ports permits unauthorized provider sends. Shared-budget, context-isolation, rendezvous and failure tests guard these boundaries.

Podcast rendezvous measurement: eight actual PCM synthesis jobs with idle hint 1 completed with ordered measured segment boundaries and zero retained workers; this verifies delivery/timing ownership rather than provider throughput.

## Cinema Director engine, vision feedback loop, and pre-spend budget gate (2026-12-08)

- **Cinema Director pure-Rust engine (`packages/tofu-media-studio/src/motion/cinema/`) — Problem:** ToFu had no deterministic geometric match-cut anchoring, optical-flow cadence/retiming, reference forensics, procedural VFX, or solo-stem beat/cut-synced audio scoring; lightweight vision-capable models (such as `deepseek-v4.1-flash` via OpenCode Go) also had zero live media/cinema tools wired into `ProductionToolPort`. **Decision:** Implement 11 pure-Rust `#![forbid(unsafe_code)]` modules under `tofu-media-studio::motion::cinema` (`image_ops`, `anchor_lock`, `flow`, `cadence`, `retime`, `forensics`, `vfx`, `cutlist`, `compositor`, `score`, `budget`), wire `DomainKind::MediaStudio` plus native `cinema_*` / `motion_video_*` tools into `tofu-core-rs`, activate `creative_plan`/`shot_recipes`/`assets`/`fonts`/`quality` telemetry and `loose` TTS-before-render timing in `film.rs` + `motion_film_owner.rs`, and document the Flash-proof 10-step playbook in `lib/motion_video/guide/CINEMA_WORKFLOW.md`. **Alternatives rejected:** shelling out to Python/OpenCV/librosa (violates Rust-only repository rule); duplicating a second video renderer outside `tofu-media-studio` (violates Standing Principle #4).
- **Multimodal vision inspection loop (`inspect_image`, `inspect_video`, auto-attached contact sheets) — Problem:** OpenAI-compatible gateways (including OpenCode Go) and `provider_wire.rs` enforce that only `role: "user"` messages may carry owned media, leaving tool calls blind to generated plates, lock sheets, and clip frames. **Decision:** Add `ToolPort::drain_pending_tool_images()` (mirroring `drain_pending_subframe_folds()`). `inspect_image`, `inspect_video`, and sheet-producing `cinema_*` tools stage verified PNG/JPEG bytes wrapped in contract-valid `ImageReference`s onto `ProductionToolPort`; `session.rs` drains them after `settle_tool` into one synthetic `Role::User { is_meta: true, images }` message so every vision protocol (OpenAI Chat, Responses, Anthropic, Gemini) receives the image on the next round without mutating `tofu-contracts`. **Alternatives rejected:** emitting `image_url` inside `role: "tool"` messages (rejected by gateways and `provider_wire.rs`); forcing the model to describe paths in text without pixel feedback.
- **Pre-spend cost quote & multi-provider media routing — Problem:** `tofu-model-routing` omitted `video_gen` and `audio_gen` from OpenAI operation capabilities, `replacement_media.rs` hardcoded Pexels `orientation: "portrait"` and relied on global `TOFU_T2V_*` env vars, and no tool gated paid media spend. **Decision:** Add `video_gen` and `audio_gen` to `tofu-model-routing`, add owner-scoped multi-provider adapters in `tofu-front-host::routes::motion::media_providers` (Volcengine Ark Seedream/Seedance I2V+T2V, Google Gemini Image/Veo/Lyria, OpenAI GPT Image, OpenRouter Lyria SSE with per-chunk base64 decoding, and aspect-aware Pexels orientation), wire `NativeEnginePortsFactory::install_media_provider` in `tofu-server`, and enforce mandatory `cinema_cost_quote` + verifiable `ApprovalToken` + append-only `ledger.jsonl` cap checks before any paid media call enters the network. **Alternatives rejected:** inventing undocumented model list prices (violates `docs/MODEL_REGISTRATION.md`; unknown rates report `pricing_known: false` and require owner confirmation); embedding a duplicate HTTP client inside `tofu-core-rs` (violates `docs/NETWORK.md`).
- **Interactive Cinema Director UX, resident-engine media execution & owner-signed durable approvals (2026-12-08) — Problem:** (1) Resident `tofu-engine serve` (`execute_job.rs`) had no `media_provider` bound, causing paid media tools to refuse in split-process deployments; (2) users had no browser UI to sign `ApprovalToken`s or inspect workspace media inline without manually attaching a git repo. **Decision:** (a) Add `tofu-core-rs::engine::tools::media_provider_exec` reusing `StorageProviderResolver::resolve_media_capability` + `web::http_fetch` and bind it in `execute_job.rs`; (b) add 4 owner-scoped OpenAPI routes under `/api/v4/motion/cinema/{file,workspace,approve-quote,taste}` (`packages/tofu-front-rs/host/src/routes/motion/cinema_api.rs`), strictly verifying conversation ownership (`conversation.get`), workspace path confinement + safe artifact MIME allowlist, and atomic server-signed `<project_dir>/approvals.json` (`approved_by = "user:{owner_id}"`) so `run_paid_media_generation` accepts `quote_hash` without requiring the LLM to transcribe signatures while refusing foreign-owner approvals fail-closed; (c) render inline image/video/audio previews, one-click budget approval bar, candidate tasting grid, and zoom lightbox via pure `motion-card/cinema.ts` + single-owner `cinema-director/controller.ts`. **Alternatives rejected:** building a separate Cinema SPA duplicating chat/composer/rendering (violates Standing Principle #4); routing `tofu-engine` back to `tofu-server` over loopback HTTP; letting the LLM self-sign approvals.
- **Unified Modeless Deliverable Studio & Coordinator↔Worker Parity (2026-12-09) — Problem:** A separate `cinemaMode` toggle fragmented Video/Cinema from Slides/PPTX and Reports, risked mode proliferation (PPT Mode, Report Mode), and left `TaskWorkerL2` without direct Slides/Report schema exposure when Coordinators delegate deliverable creation. **Decision:** (a) Retire `cinemaMode` across `contracts/conversation_settings_v1.json`, `tofu-contracts`, `tofu-front-host`, `tofu-core-rs`, and browser UI (`#cinemaModeBtn`); (b) unify Cinema/Media, Slides/PPTX (`slides_plan`, `produce_slides`, `slides_qa`), and Reports (`produce_report`) as modeless capabilities: directly advertised on writable `TaskWorkerL2` and project-attached sessions, and progressively disclosed on unattached plain chats via `reconcile_turn_tool_surface_with_deferred` (`search_tools` + `execute`, keeping eager plain-chat wire schemas `< 1,000` tokens while auto-attaching `CINEMA_WORKFLOW_GUIDE` / `SLIDES_WORKFLOW_GUIDE` on discovery); (c) lazily isolate unattached deliverable artifacts in `<data_root>/deliverables/<conv_id>/` (with read fallback to legacy `cinema_projects/<conv_id>/`), extend `/api/v4/motion/cinema/{file,workspace}` to serve `.pptx` and `.pdf` with forced `Content-Disposition: attachment` + `X-Content-Type-Options: nosniff` (refusing `.html`/`.svg`/`.json`/`.key`) and avoid false-positive bar surfacing on boilerplate code repo assets; (d) replace `#cinemaModeToolbar` with the auto-surfacing, collapsible `#deliverableStudioBar` + unified `#cinemaArtifactsDrawer` and upgrade `motion-card/production.ts` with PPTX/PDF download buttons, `pptx_qa` findings, one-click revision chips, and cross-deliverable handoffs (Report → PPTX / Cinema). **Alternatives rejected:** adding per-deliverable composer mode toggles (breaks Coordinator→Worker delegation and violates Standing Principle #4); eagerly injecting all deliverable tool schemas into every plain chat (bloats KV-cache prefix).
- **Editable PPTX Composer, Audio-Enabled Video Pipeline, Live Deck Studio & Lead↔Worker Capability Matrix (2026-12-13) — Problem:** (1) `packages/tofu-media-studio/src/slides/export_pptx.rs` and `packages/tofu-media-studio/src/slides/render_html.rs` never invoked `components::expand_page_components`, silently dropping semantic components (`metric`, `quote`, `comparison`, `timeline`, `process`, `code`), while `produce_slides` lacked semantic layouts, editable `.pptd.json` sidecar persistence, and live browser preview/editing; `patch_slides` and `restyle_slides` were unwired in `tofu-core-rs`. (2) Resident media execution lacked a TTS narration tool (`generate_speech`), hardcoded `"generate_audio": false` on video generation, and `cinema_render_cutlist` used truncating `-shortest` without narration+BGM sidechain ducking, smooth transitions, WebVTT subtitles, or post-render `ffprobe` A/V QA. (3) Coordination Leads lacked read-only planning/quoting/QA tools while `TaskWorkerL2` in isolated git worktrees deadlocked on the pre-spend budget gate because owner approvals were persisted in the canonical project's `.tofu_cinema/approvals.json` and Workers are forbidden from asking humans (`L2_HUMAN_GATE_REFUSAL`). **Decision:** (a) Add `packages/tofu-media-studio/src/slides/deck_composer/` + 8 WCAG-verified presets in `packages/tofu-media-studio/src/slides/theme_ops.rs` compiling 12 semantic slide layouts (plus raw PPTD, normalized native OOXML charts/tables, speaker notes, and PresentationML motion) to editable `.pptx` + atomic `<stem>.pptd.json` sidecar + `pptx_qa`, fix component expansion & `"$bg"` default in `packages/tofu-media-studio/src/slides/export_pptx.rs` and `packages/tofu-media-studio/src/slides/render_html.rs`, and wire `patch_slides`/`restyle_slides`/`slides_import` in `tofu-core-rs`; (b) add pure-Rust `ScoreEvent::Voiceover`, 20 ms RMS envelope sidechain ducking (`BusSpec::duck_by_bus`), `stitch_narration_segments` (48 kHz stereo WAV + synced `.srt`/`.vtt` + exact 24/30 fps frame counts), `mix_narration_with_bgm`, `ShotTransition::{Cut, Crossfade, FadeBlack}`, non-truncating `-af apad,afade` + `-t`, fail-closed `probe_av_qa`, `cinema_mux_av`, optional `generate_video.generate_audio`, and cached multi-segment `generate_speech` in `packages/tofu-core-rs/src/engine/tools/media_provider_exec.rs`; (c) separate Lead vs Worker cleanly via `LEAD_DELIVERABLE_READ_TOOLS` (searchable via `deferred_deliverable_tool_specs` on `GlobalRouterL0`/`AttendedCoordinator`/`ProjectCoordinatorL1` with zero eager wire token bloat) and expanded `is_direct_execution_tool` blocking direct mutating production on Leads, give read-only Reviewer Workers the visual/QA tool subset, and let delegated `TaskWorkerL2` sessions inherit Lead-approved `.tofu_cinema/approvals.json` from canonical parent/worktree roots (charging the canonical ledger and emitting structured Coordinator-escalation diagnostics when unapproved); (d) add 3 owner-confined endpoints under `/api/v4/motion/cinema/slides/{manifest,page-html,patch}` (with strict fail-closed CSP `script-src 'none'; sandbox allow-same-origin` mirroring `packages/tofu-front-rs/host/src/routes/slides.rs`), serve `.vtt`/`.srt` via `/api/v4/motion/cinema/file`, enrich workspace snapshots with editable slide metadata & companion VTT captions, and build the modeless 3-layer frontend UX (`frontend/src/conversation/ui/motion-card/production.ts`, `frontend/src/conversation/ui/motion-card/cinema.ts`, categorized `#cinemaArtifactsDrawer`, Video Theater Lightbox with `<track>` subtitles & playback speed, and full-screen Interactive Slide Deck Studio modal in `frontend/src/conversation/ui/cinema-director/slide-studio.ts`). **Alternatives rejected:** building a separate PPT/video SPA or composer mode toggle (violates Standing Principle #4); rasterizing PPTX slides into static images (destroys native PowerPoint editability); granting `TaskWorkerL2` direct human-question tools to work around budget approval (violates three-tier autonomy); eagerly injecting media tools onto Coordinator wire prefixes (bloats KV-cache budget).
- **Round 2 Deterministic Narrated Slide Video Engine, Full Online Slide Studio, Video Theater Subtitle Re-Dub & Modularized Deck Composer (2026-12-14) — Problem:** (1) Slides and Cinema remained coupled only by natural-language prompt handoffs instead of a single deterministic PPTX→MP4 step, and `packages/tofu-media-studio/src/motion/cinema/compositor.rs` still rendered formal titles with an ASCII-only 5×7 bitmap font unable to draw CJK or bilingual subtitles. (2) Slide Studio (`frontend/src/conversation/ui/cinema-director/slide-studio.ts`) supported only single text fields, wiped `shell.innerHTML` on every page switch (causing flicker and focus loss), lacked miniature preview thumbnails, page add/duplicate/delete/reorder, native chart/table/shape/image/bounds editing, Undo/Redo history, Video Theater subtitle proofreading/re-dubbing, and had hardcoded Chinese copy plus raw `#38bdf8`. (3) `deck_composer.rs` had grown to 2,567 lines as a single file, and tool receipts could return verbose nested arrays into model context without auto-attaching deck visual contact sheets for Lead acceptance QA. **Decision:** (a) Split `deck_composer` into cohesive submodules under `packages/tofu-media-studio/src/slides/deck_composer/` (`mod.rs`, `primitives.rs`, `layouts.rs`, `io_and_edit.rs`, `tests.rs`), extend `packages/tofu-media-studio/src/slides/patch.rs` with `add_element`, `set_chart`, `set_table`, `set_shape`, `set_image`, and durable `<stem>.pptd.history/` Undo/Redo snapshots + page ops (`add_page`, `duplicate_page`, `delete_page`, `move_page`, `reorder_pages`), and refine geometric defaults in `packages/tofu-media-studio/src/slides/components.rs` (width-aware KPI font sizing, crisp `roundRect` adjustments, centered chevron labels); (b) add `packages/tofu-media-studio/src/motion/cinema/typography.rs` + single-session `PdfPrint::capture_html_batch` in `packages/tofu-browser/src/pdf_print.rs` to rasterize CJK+Latin TrueType curved titles, frosted lower-thirds, and wrapped subtitle pills via headless Chromium and alpha-composite in pure Rust; (c) add `packages/tofu-media-studio/src/motion/cinema/narrated_deck.rs` (`slides_to_video` / `narrated_deck`) + ITU-R BS.1770-4 K-weighted LUFS metering & procedural ambient BGM synthesis in `packages/tofu-media-studio/src/motion/cinema/score.rs` with content-hashed per-page slide-frame caching (stripping speaker notes so note edits keep 100% frame cache hits) and per-page TTS caching (`[Speaker]:` voice routing + 3-tier `provider` / local CLI / reading-pace fallback) + `<stem>.narrated.json` for single-segment incremental re-dubbing; (d) wire `slides_to_video` & `revert_slides` in `packages/tofu-core-rs/src/engine/tools/` (`media_studio_tools.rs`, `domain_cli.rs`, `registry.rs`, `surface.rs`, `tool_role_policy.rs`, `mod.rs`) with explicit zero-cost-local vs paid-API budget gating, slim LLM receipts (`slim_tool_receipt`), and automatic multi-slide contact-sheet vision attachment on `produce_slides`/`slides_qa`; (e) publish `/api/v4/motion/cinema/slides/to-video` and `/api/v4/motion/cinema/video/subtitles` (`GET`/`HEAD`/`POST`) in `packages/tofu-api-contracts/src/route_registry/media_and_knowledge.rs`, `contracts/api_v1_paths/`, and `packages/tofu-front-rs/host/src/routes/motion/cinema_api.rs`; (f) decompose the browser studio into lazily code-split modules (`frontend/src/conversation/ui/cinema-director/studio-types.ts`, `slide-studio-rail.ts`, `slide-studio-inspector.ts`, `slide-studio.ts`, `video-theater.ts`) with flicker-free surgical DOM updates, miniature scaled slide previews, drag-and-drop page reorder, native chart/table/shape/image/bounds editing, durable Undo/Redo, direct `slides_to_video` export, Video Theater subtitle proofreading + incremental re-dubbing, 100% 7-locale i18n, and zero raw hex tokens (`frontend/src/styles/application/09-tool-project.css`). **Alternatives rejected:** relying on FFmpeg `libass`/`drawtext` filters for CJK overlays (breaks on minimal FFmpeg builds without fontconfig/libass); adding a separate frontend SPA or bumping the 628 KiB `main.ts` bundle budget (resolved cleanly via lazy dynamic import of Slide Studio & Video Theater plus shared motion-card helpers).
- **Round 3 Currency-Safe Cinema Budgeting, Multi-Title Curved Compositing, Streaming Split-Screen Showcase & Optical Cinema Finish (2026-12-26) — Problem:** (1) `cinema_cost_quote` treated CNY-priced models as USD (7× error) and compared mixed currencies; (2) `prepare_first_frame` used a dead cross-resolution branch; (3) `compositor.rs` supported only one global title without per-shot ink polarity or framing overrides; (4) `cinema_compare_versions` lacked side-by-side layout and audio passthrough, and showcase workflows lacked O(1)-memory dual-pane video streaming, living-backdrop optical blur/scrim with transparent serif plates, unified 35mm film finishing, cinema trailer transitions, or pure-Rust per-frame FFT spectrum export. **Decision:** (a) Add multi-currency `totals_by_currency`/`retry_ceilings_by_currency`, explicit `cny_per_usd`, and same-currency alternative matching in `packages/tofu-media-studio/src/motion/cinema/budget.rs` plus native `¥` rendering in `frontend/src/conversation/ui/motion-card/cinema.ts`; (b) persist `canvas_width`/`canvas_height` on `PlateLockRecord` and rescale `prepare_first_frame` proportionally across resolutions; (c) add `title_overlays`, `scale_end`, `TitleInk::Auto|Light|Dark`, `hard_cut_alpha`, and per-shot `sag_target`/`max_scale`/`target_x`/`flip_x`/`chroma_scale`/`dy_offset_px`/`push_ease` in `cutlist.rs`/`compositor.rs`/`typography.rs`; (d) extract `compare.rs` (stacked & side-by-side layouts + audio passthrough), add `showcase.rs` (`cinema_compose_showcase` with O(1) `Rgb24FramePipe` for symmetric `left_segments`/`right_segments`, `backdrop_blur_px`/`backdrop_dim`/`foreground_html`, `audio_normalize_lufs`, universal `SAR 1:1`/`AAC-LC 48kHz`), add `finish.rs` (`FilmFinishSpec`, `apply_living_backdrop`, `ShotTransition::{ZoomDissolve, SoftWipe}`, pure-Rust `rustfft` `fft_bands` mode on `cinema_audio_analyze`), and expose the direct `tofu-cinema-cli` binary. **Alternatives rejected:** baking arbitrary FX constants into `budget.rs` (violates Design Principle #5); shelling out to Python/OpenCV for showcase rendering or FFT telemetry (violates Rust-only repo rule).
