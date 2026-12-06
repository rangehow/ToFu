# Ingest, papers, translation, and media

> **Cutover note (2026-12-06):** paths under `lib/`, `routes/` and
> `tests/` in this map name the retired Python implementation. Current
> owners are the crates in [`../PACKAGE_MAP.md`](../PACKAGE_MAP.md); verify a
> path with `git ls-files` before following it.
This domain turns uploaded or remote source material into validated text, durable paper/library state, derived reports, translations, audio, images, and video artifacts. It owns content-specific pipelines; generic task execution, storage, and model transport remain separate domains. The enabled `generate_image` schema preserves incremental source editing, exact saved-reference reuse, project/server and multi-root routing, aspect/resolution choices, and optional sibling SVG tracing.
## Ownership
| Concern | Owner |
|---|---|
| PDF extraction and page policy | `lib/pdf_parser/` |
| File-to-text routing | `lib/file_reader/`, parser packages |
| Paper library and ingestion | `lib/paper/library.py`, `harvest.py`, paper routes; [research cycle contract](../RESEARCH_CYCLE.md) |
| Research cycle | `lib/research/`; [research cycle](../RESEARCH_CYCLE.md). Reuses task execution, reader and owner-scoped workspace CAS. |
| Paper reports/review/insight/QA | focused modules under `lib/paper/`; typed browser owners compose once through `frontend/src/features/paper/panel-owners.ts`; retained report/reader presentation lives only in manifest bundle `paper-reader-presenters` |
| Paper pure planners (tool epoch, ideate/survey/harvest decisions, citation classification, LaTeX/SyncTeX layout, artifact projections) | `packages/tofu-paper/` (`tofu-paper-cli jsonl`); Python keeps registry assembly, model/HTTP/PDF/TeX transport, and storage I/O |
| Paper podcast and browser media presentation | `lib/paper/podcast_engine/`, `podcast_runtime.py`; the same typed-owner composition boundary; retained podcast/video presentation lives only in manifest bundle `paper-media-presenters` |
| Paper text translation (reports, review reading view) | `lib/paper/translate_engine.py`, `translate_runtime.py`; shared `/paper/translate/{start,poll,abort,lookup,cache}` routes |
| PDF block translation (text, budget, glossary, injected transport) | `lib/pdf_translate/`; [translation contract](../PDF_TRANSLATE.md) |
| PDF translation re-layout (length-aware geometry only) | `lib/pdf_relayout/`; [re-layout contract](../PDF_RELAYOUT.md) |
| PDF translation rendering (copy non-text content, repaint planned lines) | `lib/pdf_parser/render.py`, `lib/pdf_parser/layout.py`; [render contract](../PDF_TRANSLATION_RENDER.md) |
| PDF translation end-to-end path (extract → translate → solve → render → gate) | `lib/paper/builds/pdf_translation.py`; [render contract](../PDF_TRANSLATION_RENDER.md#end-to-end-entry-point) |
| Full-document translation HTTP entry and transport binding | `routes/paper_pkg/_pdf_translation.py`, `lib/paper/builds/pdf_translation_transport.py`; typed browser owner `frontend/src/features/paper/fulltext.ts` |
| Immutable TeX builds and artifacts | `lib/paper/builds/`, `routes/api_v1/paper_builds.py`; [build service](../PAPER_BUILDS.md) |
| General translation | `lib/translate/` |
| Transcription/audio | `lib/transcription/`, audio routes |
| Image generation/editing; shared MIME sniff/fullscreen/download UI | `lib/image_mime.py`; focused image services and tools; `frontend/src/image-viewer-actions.ts` |
| Chat document/video attachments | `lib/media_attachments.py`, `lib/knowledge/`, `routes/api_v1/media.py` |
| Chat video analysis | `lib/video_analysis/`, `routes/api_v1/videos.py` |
| On-demand video inspection (`inspect_video` tool) | `lib/video_analysis/_inspect.py`; adapter `lib/project_mod/read_tools.py::tool_inspect_video`; schema `lib/tools/video_inspect.py` |
| Motion video / conversational slide editor | `lib/motion_video/`, motion routes/tools; `frontend/src/features/slides.ts` and typed `features/slides/` owners ([render lifecycle](../RENDER_CONTRACT.md#projection-and-dom-rules)); owner-scoped slide API retains patch/rollback authority. |
| Durable artifacts | artifact/storage services, Sidecar domain operations |
## Ingest flow
1. Validate type and source authority before expensive work.
2. Stream or stage bytes through the upload boundary; never trust a filename as a storage path.
3. Select one parser through the file router.
4. Preserve page/section provenance and isolate page-level parser failures.
5. Canonicalize extracted text and metadata.
6. Commit the source row and required derived metadata atomically.
7. Start optional report, translation, podcast, or video work through a declared task runtime.

Remote fetches cross the shared URL/egress safety boundary. Parser fallback is explicit and diagnosed; it must not silently return an empty successful document.

**Grouped PowerPoint content — Problem:** visiting only top-level slide shapes silently omitted text and tables inside groups, and generated slide headings made a visual-only deck look like extracted source text. **Decision:** the shared PPTX extractor traverses group children at their position in slide order, including nested groups, and applies the existing text/table handling to each real leaf. It reports slides without extractable source text, returns no body for a wholly textless deck, and preserves explicit truncation markers. Local reads report the absence as an error; knowledge ingestion keeps real extracted images with `pptx-visual-local` provenance and the warning, or refuses when no visual evidence was retained. Parser failures are never hidden by visual fallback. **Alternatives rejected:** a recursion or shape-count cutoff would replace the loss with another private omission; treating generated headings as text would fabricate evidence, while refusing a valid visual-only deck would discard its images. Verify `tests/doc_parser/test_pptx_grouped_shapes.py` and `tests/doc_parser/test_pptx_visual_only.py` with synthetic PPTX bytes and the parser, local-reader and knowledge-ingest entry points.

**Import-time MuPDF state.** `lib/pdf_parser/_common.py` probes `pymupdf4llm` with `importlib.util.find_spec` only; the module is imported lazily by `pymupdf4llm_module()` at the Markdown call sites. pymupdf4llm's helper bodies call the process-global `pymupdf.TOOLS.unset_quad_corrections(True)`, which changes glyph ascender/descender geometry for every later text extraction in the process and corrupted table cell text in unrelated PDF paths. `import_preserving_quad_corrections()` snapshots that flag (the no-argument call returns it) and restores it after the import, including a failed one. The glyph-based table reader in `structure.py` depends on the caller's flag, so importing the PDF domain must stay inert. Verify `tests/pdf_parser/test_pdf_import_side_effects.py`.

**Scanned-page boundary.** `lib/pdf_parser/page_source.py` classifies each page from extractor output only (`extract_page_sources`, or `classify_structure` over `lib/pdf_parser/structure.py`): a page with at least 50 non-whitespace characters in text blocks is `born_digital`; anything the structural extractor marks unsupported, or any page below that character floor, is `scanned` and routes away from the layout-fidelity path with an explicit `scanned_unsupported` status. `require_translation_text` refuses a scanned page and an empty born-digital source, so a scanned page can never be published as an empty translation. `lib/pdf_parser/ocr_geometry.py` is the CPU-only capability probe: it runs the installed Tesseract as a subprocess and returns line text with pixel geometry. It uses no model API or network and is not wired into the translation path; its scanned-path accuracy is specified only by the synthetic raster fixture.

## Chat attachment state
The owner-scoped Knowledge repository is the single persistence authority for chat documents/videos: one original, parsed chunks, and derived visuals. The chat layer has no parallel PDF-text store, video directory, or frame registry.

Scopes are `draft`, `attachment` (explicit ref), `library` (global retrieval), and `shared` (both, one source). Digest reuse changes scope instead of copying bytes; removing one side of a `shared` document demotes it to the other scope, and source plus derived assets are deleted together only when neither surface retains it.

New Turns carry complete server-resolved ref lists in `projection.attachments` and image ref lists in `projection.images`, never text, transcripts, frames, originals, or base64; missing/foreign IDs are rejected. Frozen historical inline images are not rewritten — only the conversation `refs` view swaps eligible duplicate bytes for an authenticated owner/revision/index-fenced lazy URL, leaving `full`, persistence, and model reconstruction unchanged. Native MCP image results are owner-scoped `attachment` documents: each image is capped at 8 MiB, each Turn at 40 MiB, and persistence failure does not fail the tool's text result. Continue/checkpoint-resume preserves existing image refs; regenerate owns a fresh list. At model-request time, relevant text shares a 96k-character request budget while bounded document visuals/model-aware video frames become request-local blocks. `att_media_<document-id>` and `/api/v4/media/attachments/<id>/source` reopen owner-authorized content without exposing its disk path.

That browser link has one builder, `lib/media_attachments.py::attachment_source_url`: attachment `sourceUrl`, MCP image `preview` and `read_tool_artifact` media tiles all use it, and clients render it verbatim as `<img src>`, outside transport path rewriting. Problem: a handler-local copy pointed artifact tiles at the retired v1 metadata route, and its test pinned that string. Decision: one builder, specified by fetching the emitted `sourceUrl` through the mounted routes. Alternative rejected: rewriting legacy image URLs in the browser, which would hide server drift. Tool rounds already persisted with the old link are frozen history and are not rewritten.

Files received over a channel (大象 images, files and voice; [CHANNELS.md](../CHANNELS.md) C9) enter through `lib/media_attachments.py::ingest_received_file` as `attachment` documents. A format the parser reads is indexed exactly like an upload (images with deferred OCR, so model projection and `inspect_image` see them); any other format, or a document the parser rejects, keeps its verbatim original through `create_media_source`. A new record carries `origin: channel` and its event ID; a digest match reuses the owner's existing record unchanged. Nothing on this path is extracted, executed or opened. Files a project lead attaches to a message for another conversation enter the same way with `origin: agent_message` and the sending conversation (`lib/conversations/lead_attachments.py`, the admission boundary). A ready attachment that has neither extracted text nor an image projects to the model with `original file: <stored path>`, so any file type stays usable.

Attachment text allowance is allocated in transcript order. Adding an attachment does not redistribute an older attachment's already-sent text. Exhaustion emits an explicit marker and recovery reference; the aggregate/per-document ceilings remain enforced. Completed-task replay retains admitted text and rechecks source availability before reuse. Tool screenshots use the same immutable media source store, with bounded `toolModelContent` references distinct from UI display text; model hydration checks the owner and returns a detached image block projection.
## Chat archive drops (stored, not extracted)
A `.zip`/`.tar(.gz)`/`.tgz`/`.tar.bz2`/`.tar.xz` (or single-file `.gz`/`.bz2`/`.xz`) dropped on the composer goes to `POST /api/v1/media/attachments/archive`. `lib/chat_workspace.py::store_archive` copies the bytes verbatim into a fresh, auto-suffixed `uploads/workspaces/<stem>/<archive>`: only a printable basename with an archive suffix is accepted, bytes land in a part-file that is fsynced and renamed, and the directory is removed on any failure or empty upload. The client mounts that directory as a project root through the normal `set_paths` path, so the model sees the archive in its workspace and inspects or unpacks it with `run_command` when a task needs the contents. The chip stays `parsing` until the mount settles, and a send waits for it (bounded) because the turn captures project roots before submission. The sent turn then records it in `pdfTexts` as a typed `kind:"archive"` entry (`name`, `sizeBytes`, `archivePath`, `workspacePath`; no `text`), so the message keeps showing it like any attachment and the model request names the stored path instead of inlining a 0-character "PDF Document" (`conv_message_builder/_transform.py`). Problem: the chip used to be excluded from the payload, so a dropped ZIP vanished from the sent message and the model was never told it existed. Alternatives considered: a media-attachment `kind` (needs a knowledge-store attachment ID that a verbatim archive does not have) and a separate turn field (duplicates the file-lane projection, persistence and rendering for one item type). Drag-and-drop and the file picker share one classifier (`upload.js::_routeComposerFile`); a file no lane accepts raises a visible `upload.unsupported` notice instead of disappearing. Unlike `POST /api/v1/project/upload-archive` (which extracts into an already-attached root), this works with no project set.

Problem: eager extraction wrote one file per member, refused or rewrote archives the extractor could not represent, and decided the archive's meaning before the model saw the request. Decision: store the upload as sent; the model already owns workspace tools for listing and extraction. Alternatives rejected: extraction by default with an opt-out (more policy surface for something the model does on demand), and indexing members into the knowledge store (multiplies the per-document write cost described below). The TeX paper-preview hint that followed extraction no longer fires on drop; preview discovery applies once a TeX tree is unpacked.

## Composer document uploads
A dropped, picked or pasted document shows its chip immediately in the `parsing` state, like a PDF. Removing the chip aborts the request, and a reply that still lands releases the server copy; a failed upload removes the chip with a visible reason. A send captured while a document is still uploading waits inside the send pipeline after the optimistic turn appears. Afterwards a document with an `attachmentId` joins the `attachments` lane, and one that failed or never finished is dropped with a warning rather than reaching the model as an empty legacy document. In-flight chips and archive labels are not persisted across reload because an interrupted upload cannot resume.

Known limit on native TofuDB: one document create publishes every derived search posting in a single transaction, and commit fsyncs each new block file and shard directory while holding the writer. A 133,550-character mixed CJK/English `.txt` (94 chunks, about 53,000 postings) took 10–19 s on an isolated certified-engine authority, against 0.05 s at about 11,600 postings, and exceeded the 60 s command budget on the production volume. Other writes, including Turn submission, wait for the duration. The composer changes keep the UI truthful but do not shorten that write; the remedy belongs to the engine commit path.

The native composer document upload uses the knowledge owner's local text, CSV,
TSV and RTF parsers. It stores the original in the owner's source directory
before creating the indexed draft. Identical uploads reuse that owner's
document and source. The draft-delete endpoint removes the document and
original. Formats whose native parser is currently unavailable return
`attachment_format_unsupported`.

The composer upload endpoint stores PNG, JPEG, WebP and GIF originals as
Knowledge image drafts. It identifies these formats by their byte signatures.
Image drafts reuse the owner’s source and digest identity, expose authenticated
source and preview URLs, and use the same draft cleanup as documents.

An ordinary image Turn submits its Knowledge attachment IDs. The storage
authority resolves and retains each image in the transaction that creates the
Turn and its worker. The Turn projection and checkpoint keep the image
reference and digest. The resident opens the original under the signed-in
owner and verifies the retained digest, size and format before encoding the
image for the selected API-key protocol. Regenerate reopens the retained
images for the submitted Turn. Edit and resend can replace the image list
under the submitted Turn's revision fence. The same storage transaction
resolves and retains any replacement image IDs under the signed-in owner.
The composed-server image, document and video tests use the same durable
Attempt wait. Its `startedAt` begins the settlement budget after the resident
claims the work. These tests verify provider request contents on TofuDB and
SQLite.

An ordinary video Turn retains the selected Knowledge video by owner, ID and
digest. The resident verifies the original and projects its bytes to the
selected Gemini native route. The request follows the provider's inline
video size limit, which covers the entire encoded request. The Turn and
checkpoint keep the reference. Ordinary video Turns currently use Gemini's
inline media path. Larger requests need separate Files API support.
Regeneration preserves a retained video or resolves an explicitly edited
video list against the same owner's sources. The input projection revision
guards the edit, and an empty list clears the videos.

Ordinary chat Turns accept ready indexed document references. The selected
storage authority resolves each ID under the signed-in owner, builds the
displayed attachment from its own record, and promotes any draft in the same
transaction that creates the Turn and its worker job. A draft-only delete
checks the scope again inside its own transaction, so it cannot remove a
document retained by a concurrent send. The resident reads the indexed text
through owner-scoped storage, pins it to the digest saved on the submitted
Turn, and includes it in the model request for send and regenerate.

Documents commit before `ready`. Videos take an owned processing handoff with no capacity count, TTL-reclaim scratch, and commit the original before analysis; turns may reference `processing` video. Frames/storyboard/transcript replace atomically; durable status survives worker registry expiry/restart. Transcript and storyboard calls each mint a bounded request-only model-routing v2 group for the attachment owner, hard-pin provider-only dispatch to that group, and dispose it after the background stage; they never borrow a process-global credential. Historical `pdfTexts`, `videos`, and `/api/videos/<filename>` are read-only compatibility. Classic local PDF extraction tracks unfinished work without count admission; independent pooled parses start in separate one-worker processes on demand. The fixed `TOFU_PDF_PROCESSES` hint governs idle reuse, while explicit parser/output policy stays at the parser boundary. Future timeout does not release still-running work or start a second parse; only construction failure before publication permits an inline fallback. An ambiguous submission joins its own executor before release. Knowledge holds that same lease across validation, text, OCR, visual/source persistence, and repository commit; per-image and input validation remain separate policies; aggregate visual bytes are file-backed and knowledge supplies no private extracted-text ceiling. One document create/replace publishes records, asset references and derived search terms in a single storage transaction. Aggregate search terms have no private transaction-write quota or proportional trimming; storage format validation and atomic rollback retain their own authority. VLM PDF transcription starts independent whole-document work on demand; fixed worker hints govern idle reuse. Separate page-call/rendering policy, task deadlines, actual 429 attempts and owner-scoped cancellation remain, while fresh terminal results are retained for their retrieval TTL without count eviction. Optional knowledge-asset vision descriptions start independent opted-in owners on demand. The fixed `TOFU_KNOWLEDGE_ENRICH_WORKERS` hint governs idle reuse, each owner turn claims one durable asset, and restart recovery traverses every exclusive-owner-ID inventory page. Same-owner deduplication and stop/revive ownership remain; surplus idle carriers retire immediately. Before claiming an asset, each worker verifies the owner's runnable v2 vision routes; its paid description call uses a bounded request-only group under a hard pin and disposes that group in `finally`. This keeps image bytes in the repository instead of a memory queue and prevents one large corpus from starving another owner. Single-page classic fallback, expansion bounds, line/math normalization and cleanup live once in `text._extract_classic_page`; the caller retains document locking, global heading inference, admission, ordered progress and whole-document truncation. Problem: page jobs need identical page policy. Decision: share the serial helper; duplicating worker fallback/normalization risks diverging extractor provenance. This refactor alone changes no scheduling or defaults.
## Knowledge visual-enrichment consent

The native knowledge Settings route accepts `visual_enrichment: false` and
persists it through the selected storage authority. One owner-scoped command
revokes consent and makes pending library and shared assets ineligible. It
preserves running and completed work, and preserves retrieval unless the
request also changes `enabled`. A claim checks the owner's current consent
inside its transaction, including attempts to reclaim an abandoned running
asset after consent was revoked. Enabling visual enrichment returns
`visual_enrichment_unavailable` until a resident worker owns the queue.
The SQLite and TofuDB HTTP cases in
`packages/tofu-server/tests/support/knowledge_asset.rs` check the activity
projection and saved preferences after server restart.

## Paper state

The Rust paper library saves and deletes shelf entries through the selected
storage authority. SQLite binds each command to the configured owner and
uses the existing transaction receipt. An update preserves the stored
creation time and fields omitted from the request.
PDF upload publishes that same library record before acknowledging success.
When the browser supplies a paper ID, upload and reader reopen use that ID.
Uploading the same PDF again preserves its saved reader annotations.

Library detail and shelf lists inspect the bounded cross-reference envelope
of short local PDFs. Valid short files remain visible. Truncated uploads
and missing files are filtered per entry, so other rows stay available.
The prune action removes an invalid stub's owner-scoped shelf row only
when the filename, hash and update time still match the inspected row.
The action skips unavailable files. Shared source files remain under
upload retention ownership.
Library write receipts use fixed-width random suffixes so every accepted shelf
ID fits the separate storage command-ID wire limit.

**Native Podcast admission.** A browser start reuses an exact saved variant
or loads the caller's persisted report. The script writer must be a canonical
loopback language model with explicit zero USD input and output prices. A
configured speech route must meet the same owner, route and price conditions.
Every media rate declared for the selected speech model must also be a
non-estimated zero for a supported speech unit. A priced or invalid speech
selection fails before either provider receives a request.
Without a speech route, validated scripts publish as script-only. The existing
task registry coalesces live requests for the same owner, tenant, paper,
variant and writer. A different writer for the same active variant receives a
conflict.

Script completion uses the Rust structure, duration, source and figure
checks. The audio path requests the validated script's chunks through the
shared WAV speech transport and joins consistent 16-bit PCM with the Podcast
pauses. Chapter positions and duration come from measured frames. A new audio
file is durable in the exact owner's paper directory before the selected
authority publishes its path. Polling returns completion only after the
authority acknowledges the row. An acknowledged audio row adds one PCM
artifact bounded by the existing assembly limit. The five-part regression
writes a 51,264-byte WAV in each storage configuration, including pauses. A
later forced run writes a different artifact so a failed or unconfirmed replacement cannot remove a
prior file. The exact transcript and byte-range audio remain available after
API restart. In-flight work runs in the API process and can be interrupted by
a restart. The catalog supports speech prices per million input characters and
per generated second, including tiers and estimates. The WAV exchange supplies
audio bytes. The paid speech path needs a provider-bound billable quantity and
unit, the exact admitted rate and tier, and durable per-request settlement
before publishing completion. The existing direct-model billing path settles
USD token receipts. Measured PCM positions and assembled pauses serve playback.

The public abort route resolves the original task ID within the caller's owner
and tenant. Before publication begins, it waits for the local provider
transport to close and for the worker to record `aborted`. A repeat returns the
same confirmation. A stop during or after publication reports a conflict and
preserves the saved result.

**Podcast tab reads.** Status compiles the authenticated owner's available
speech routes from the model-routing catalog. Saved podcasts use the exact
paper hash, mode, language and configured default voice. The lookup and
transcript return the same cached script and media reference. Audio URLs
require a completed row and an existing file confined to the owner's
paper-specific upload directory. The transcript remains readable when its
audio is unavailable. An interrupted row preserves its interrupted state
in the browser.

**Browser report reopen ownership.** Problem: a method-absence branch repeated
live/preferred/fallback resolution in the browser beside the server resolver.
Decision: `report-runtime.ts` calls `Api.paper.reportResolve` once. The shipped
`createEndpointRegistry` always constructs that method alongside `reportLookup`
from the same `createPaperEndpoints` source; both address `/paper/report/lookup`.
The removed branch tested only JavaScript method absence, not HTTP status or
server capability, so it supplied no server-version fallback for this compiled
client. Deepen refreshes its saved metadata through `reportCache`, which
sends the exact paper hash and report language to the standalone Rust server.
Cached hits on `POST /api/v4/paper/report/lookup` share the same Rust projection.
Only plain English and Chinese reports can fall back to each other, with
companions from the selected language. An exact authenticated owner, tenant,
paper hash, and language match reconnects the current process’s running worker
before cache selection. When the worker completes, its native poll returns
the generated report. Active reconnect follows the worker process’s lifetime.
Paper Stop looks up the exact report worker by task ID, owner, and tenant.
The worker chooses its completion or Stop receipt under the same registry
lock. An acknowledged Stop confirms local provider transport termination,
and repeated Stop requests share that result. A previously completed report
retains its terminal snapshot. Provider-side charges follow the provider's
request and usage evidence.
Alternative rejected: retaining a second browser resolver solely for incomplete
test facades creates an unexercised production policy. The real endpoint-registry
spec checks single-lookup payloads and the separate Deepen cache request; review
venue/language and fallback-report specs exercise the resolving method.

The paper library and derived records are owner-scoped Sidecar state. Normal browser shelf reads use one fail-open file snapshot, hydrate one owner/id detail, and retain two. Reader detail omits the retired Babel text cache; metadata/QA writes serialize; hashes stay canonical. First content retries until ack; typed Report/Review state caps each language and validated reading-position map at 2,048 entries, retains 12 report snapshots, generation-fences same-paper starts, and hands provisional Stop intent to the returned task ID. At most 32 rebuttal drafts of 40,000 characters survive locally. Known papers start by hash: live/cache hits read no body, a true miss projects at most 120,000 owned characters, and only an explicit pre-dispatch source miss permits one bounded browser fallback. Reopen resolves live work plus preferred/fallback cache in one HTTP request; one owner-scoped Sidecar aggregate selects the base and returns only that language's Insight/termfill/checkpoint rows (four queries to one, at most eight offered siblings), without importing generation engines. Stale translation aborts, and cancellation-fenced tasks are never rejoined. **Full-document translation entry — Problem/Decision/Alternatives:** the third-party Babel PDF tab offered whole-paper *text* translation beside the rendered document, while Tofu now owns a born-digital PDF pipeline that preserves layout, figures and tables. The tab, hidden host, reader and local cache plumbing (`babel.ts`, `babel-reader.ts`, `#paperTranslateContent`, `babelCache` client state) were removed; the shared `/paper/translate/*` task routes remain only for Report review text translation. **Decision:** the `fulltext` tab is one typed owner, `frontend/src/features/paper/fulltext.ts`. It reads `GET /api/v4/paper/translate/pdf/status`; only a configured text route enables the action. `POST /api/v4/paper/translate/pdf` submits `{paper_id, paper_hash, target_language}` to the owner-scoped stored PDF and calls `lib.paper.builds.pdf_translation.translate_pdf`; the response is the translated `application/pdf` with page/translated/refused/gate headers. The transport binding (`lib/paper/builds/pdf_translation_transport.py`) is the shared model dispatch, resolved explicitly; when no text route exists the status says so, the button is disabled, and the POST answers 409 before any pipeline work. Gate failure answers 422 with no artifact. **Alternatives rejected:** keeping an unreachable host “for its implementation”, browser-side translation, inventing a fake production translator, and publishing a gate-failed PDF. Guards: `tests/frontend/test_frontend_paper_tab_surface.py`, `tests/frontend/test_frontend_paper_fulltext.py`, `tests/paper/test_paper_pdf_translation_route.py`.

**Cached report projection.** The Deepen refresh previously handed saved
reports to the retired backend. `POST /api/v4/paper/report/cache` now reopens
the authenticated owner's exact report and its language-specific Insight,
termfill, and checkpoint rows through one `paper.report.reopen` storage read.
Structured companions retain their separate fields, legacy Markdown sections
are deduplicated, and review and rebuttal suppress report images and
companions. The cached view adds figures only from complete local manifests
with valid, same-paper assets. The existing figure URL serves a matching
legacy image through the same manifest and file checks. This avoids per-row
reads, browser-side language fallback, and generation or remote retrieval
during reopen.

Long pipelines checkpoint at semantic stages (see Invariants). Abort closes runtime state and prevents later background callbacks from overwriting a terminal result. Auto-research overlaps its two independent primary judges behind a two-call ceiling; only material disagreement adds a third call, and final repository publication retries after every model-backed checkpoint. The survey boundary treats `open_gaps[].id` as a mechanical cross-stage handle: missing or duplicate model-authored handles are repaired deterministically after evidence verification, while the stage gate rejects any artifact still lacking a usable handle before ideation begins.

`POST /api/v4/research/records/{task_id}/resume` can finish an owned,
non-budgeted discovery record whose five workflow stages and durable
publication acknowledgement are already checkpointed. It reconstructs the
terminal result and usage from the frozen artifacts, then updates the run and
its list index together through storage CAS. A retry returns the same task
identity with a deduplication receipt. This also recovers a legacy run still
marked running when its publication checkpoint was saved before the terminal
record write. Workflows with unfinished model-backed stages and budgeted
discovery still require their native execution owner.

When harvest, survey, ideation and evaluation are checkpointed, record resume
can run the deterministic publication stage. Both storage authorities commit the
survey, evaluated ideas, terminal record and list index together. Existing
artifacts with identical content can be acknowledged again. An artifact
conflict or stale record version rolls back the entire transaction.

`POST /api/v4/research/actions/{task_id}/resume` can settle an owned manuscript
on TofuDB or SQLite. Recovery requires the original executor to have exited
on its recorded host, the first response to carry a matching native Responses
final-answer item with no tool calls, and verification of the original request,
usage and workspace revision.
Both authorities recheck the executor identity and the response digest in the
original usage receipt while committing the workspace and terminal together.
Retained reasoning items before the final answer are permitted and stay out
of the recovered result.
Recovery verifies the visible root answer against the concatenated native text
parts in their original order. Incomplete answers and non-text output still
require the resident continuation owner.
Disabled capabilities and bindings for other actions do not block recovery.
The no-tool settlement path requires the recovered action to have no enabled
applicable capability.
The original accounting is retained without a further model call. Actions
with unfinished model calls, tool effects or later rounds require their
resident continuation owner.

A completed first-call analysis can also recover claims from a retained,
accounted final answer. Its cited current runs must match independently
successful experiment terminals for the same owner, direction and language.
The existing analysis cleaner removes unrecognized references. SQLite and
TofuDB recheck every named experiment terminal, its receipt and the workspace
revision in the same transaction that saves the claims and analysis result.
A repeated resume returns the terminal receipt. Missing, replaced or mismatched
source receipts leave the original workspace and accounting intact.

A completed auto-research direction opens an owner-scoped Research Foundry program. `contracts/research_program_v1.schema.json` is the authority for its falsification protocol, capability bindings, run/claim caps, LaTeX source tree, and compile/publication receipts. `PUT` uses compare-and-swap (409 on stale); submission readiness is derived, never a stored percentage. `research-action` jobs (`experiment`/`analyze`/`manuscript`/`compile`/`publish`) reuse the guarded Paper Agent loop with a narrower least-authority epoch: an MCP tool runs only when its exact namespaced name + schema hash are saved under a capability, and deterministic settlement requires a successful call receipt (model prose cannot assert a passing run/compile/publish). Report/Q&A/Deepen loops freeze one `PaperToolEpochV2` (provider wire projection + server-owned executable catalog); `tools.schemaBudgetTokens` applies the optional-tool cost target, and the fixed `search_tools`/`execute_tools` pair routes through the shared permission/validation/approval/settlement pipeline. These stages share one finite-progress policy: three identical call+world rounds halt before a fourth duplicate execution, and an aborted Q&A loop stays `aborted`.

`GET /api/v4/research/capabilities` projects the enabled tools already indexed
by the authenticated owner and tenant's live resident MCP bridge. The API uses
the authenticated control endpoint for the current execution incarnation and
reads its catalog snapshot. A catalog read performs no new connection, remote
tool listing, or invocation. For an owner with no enabled MCP server it returns
the built-in capability list with an empty tool inventory. An enabled owner
whose live snapshot is unavailable receives `503 mcp_runtime_unavailable`.
Catalog entries describe tools and retain the existing explicit binding and
receipt requirements for any execution.

**Paper search batches — Problem:** the research-only and full-catalog adapters share the `web_search` array schema, but a Paper-local slice discarded accepted occurrences. **Decision:** send every valid occurrence through the shared ordered runner. Preserve per-item freshness and vertical (including an explicitly forced vertical), input order for model feedback, and `_q` plus zero-based `_queryIndex` for repeated-query attribution. The executable contract rejects invalid calls before any provider entry; the legacy no-contract path reports invalid entries while running valid siblings.

Both adapters publish one shared `tool_progress` per settled original search/fetch occurrence: constant `batchTotal` including invalid slots, 1-based `batchDone` in observed completion order, and only the original ordinal (`item N`) and closed `ok`/`failed`/`invalid`/`cancelled` status in `batchItem`/`detail`. The runner's typed receipt distinguishes rejected submission, failed future, actual Stop skip and normal return. Neither submission nor worker failure can be relabelled by a later Stop; only the worker entry guard can report a Stop skip. Returned provider values still require valid search diagnostics/evidence or delivered fetch content for `batchOk`. Unknown/malformed diagnostics fail closed. Schema-rejected calls emit no item progress; legacy frames without the optional batch fields remain valid. Search still joins accepted work and retains the guarded loop's whole-tool abort behavior. Progress does not authorize execution or change the result budget.

Report and recommend sinks use the [shared carrier-bound publication fence](../DEFENSIVE_PATTERNS.md#bind-local-event-publication-to-the-task-carrier). A late frame from a retired generation cannot enter a replacement's replay or push stream; already-accepted frames keep their original owner. This is a local defense, not evidence that ordinary workers emit after replacement.

| Correlation input | New progress surface | Existing surfaces and pairing |
|---|---|---|
| Opaque non-secret tool-call ID | Preserves the ID; no query, URL, diagnostic, or provider error text is copied into progress. | The same ID pairs with start, done and the model tool message. Start/arguments and final results retain their pre-existing content. |
| Provider/model ID itself contains sensitive text | Preserves the ID verbatim; that field is a residual copy, while the ordinal and controlled status do not echo the value. | Start, done and the model tool message also carry that identity. Redacting only progress would break the pair, not make the whole chain private. |

A presentation alias, if separately introduced, must be stable per admitted occurrence across start/progress/done, push and replay; the provider's assistant/tool message pairing must still use its original protocol identity. The Paper producer does not mint or infer such an alias from untrusted ID text. **Alternatives rejected:** adding a Paper-only batch cap, running a second executor, or inventing another event dialect would silently narrow coverage or duplicate the shared owners. Guards: `tests/paper/test_paper_web_search_batch.py`, `tests/paper/test_paper_batch_progress_events.py`, `tests/paper/test_paper_batch_progress_privacy.py`.

The Report, Review, Q&A and recommendation timelines fold those receipts into the live tool occurrence that `tool_start`/`tool_done` already own (`frontend/src/features/paper/tool-batch-progress.ts`). A present call ID must match exactly; insight runs use their own recycled round space and therefore always require it, while legacy ordinary frames may use one unambiguous round. `batchDone` advances monotonically, so a reconnect/replay window that begins mid-batch continues at the CURRENT ordinal instead of restarting at zero. Every distinct unsuccessful ordinal raises the observed-failure count shown as a lower bound. `tool_done` (including a producer rejection) or the task's terminal event settles the row and fences later item receipts. Only the counter and closed status reach the row; item labels, queries and provider detail never do. Guards: the co-located `frontend/src/features/paper/*.test.ts` files and `tests/frontend/test_frontend_paper_batch_progress.py`.

**Execution reuse — Problem:** report generation, Q&A and Deepen already enter the shared guarded agent loop, but report still duplicated full-catalog tool-round projection and feedback. **Decision:** all three use `tools.make_paper_task_tool_executor`, retaining explicit workflow executor/event ports, the same owner-bound shim, raw argument validation, cancellation predicate, rejected status and bounded result feedback. Report opts into the existing `llmRound` live-event field so multiple tools remain beside their model round in the inline timeline; Q&A and Deepen keep their existing event shape. Prompts/context fencing, model settings, draft resets, canonical report body, usage, durable publication, cache/cost and terminal error/abort settlement remain with each workflow. **Alternatives rejected:** a new generic engine duplicates loop authority; routing report through another worker's terminal runtime loses distinct publication and abort semantics; dropping the round index breaks report timeline grouping. Guards: `tests/paper/test_paper_task_tool_executor.py`, report abort/artifact integrity, Q&A/Deepen and full-tools suites. Shipped/default paper tools budget through an internal `ToolResultEnvelopeV2`, then put only its sparse semantic projection in the model message and retain the bounded evidence sidecar on the round. One result is at most 8,000 model-visible tokens and all results from one logical model round are at most 24,000. Oversized evidence is stored only through the semantic, owner-scoped artifact repository and continued with `read_tool_artifact` or `search_tool_artifact`; production paper application data never exposes a disk path or SQLite detail. Batched local file reads reuse the shared per-file projection contract, so every requested path remains represented even when a large first file exhausts preview space; paper adapters consume the same request-local sidecar before persisting their round state. Continuation tools join a non-empty paper epoch only for a positive owner, while owner-less compatibility calls stay bounded and return no invented recovery handle. The registered `tool_result_v2` experiment may explicitly select the bounded legacy adapter for its control arm. Such a run is request-local: it neither reads nor overwrites the canonical report/deepen cache, and its model+config fingerprint cannot join another arm's live task.

The reading workbench (`frontend/src/features/paper/workbench.ts`) is the default Paper entry. **Problem:** six peer tabs hide a useful reading order and scatter media discovery. **Decision:** show the selected source, a settled report's canonical thesis/excerpt, up to six real report headings, and a Studio shelf. Report lookup reuses the report owner with `readOnly`, so a pending regeneration intent cannot start paid work from the overview. Question actions reuse paper QA; Studio opens the existing podcast/video/translation/review owners. Media badges reflect only a matching paper hash and otherwise invite an explicit lookup. The kit owns navigation, keyboard behavior, and controls. **Alternatives:** a second summary generation/cache or media polling loop would duplicate authority and cost; neither is introduced. The workbench retains one DOM and no background poller. Canonical report excerpts remain identified as generated interpretation; the original stays visible in the paired PDF reader.

Q&A source checking (`frontend/src/features/paper/evidence.ts`) treats short answer blockquotes as unverified search queries. **Problem:** section references and model-generated page numbers do not prove that an answer matches the source. **Decision:** request at most three verbatim paper excerpts, distinguish report interpretations/external findings, and search the displayed PDF. Only actual PDF text matches receive page actions; a match confirms wording, not the answer's interpretation. Misses, unavailable text, truncation and failures remain explicit. Search shares the PDF reader's page/text/result budgets and normalizes whitespace/NFKC only; it adds no index, provider call or durable cache. One dialog/search is aborted on dismissal, paper teardown or replacement; source generation and selected-paper identity fence late results and navigation. Page actions show the source before layout-dependent navigation and restore reader focus after modal dismissal. At most six short quotes per settled bubble receive kit actions. **Alternatives:** trusting model page numbers or adding a second citation store would introduce unverified authority; fuzzy matching could misrepresent support. Neither is used.

**Report/review reader — Problem/Decision/Alternatives:** the desktop TOC disappears on phones and cached documents lack visible source identity. `report-reader.ts` adds the source, reading purpose, original-PDF action and a keyboard chapter menu bounded to 32 actual artifact headings; ready states use the shared factory with explicit generation. Source id/hash and teardown fence every control; the Report owner releases reader scopes, while retained rendering keeps audit cards, anchors, progress, notes and deepen. Rejected alternatives: inferred page citations, a second summary generator and replacing the existing task owner. Initial library hydration preserves the upload input node and newer source selection/optimistic rows; late results cannot clear them (`test_frontend_paper_entry_race.py`). Notes and deepen bind the clicked canonical document, freeze source/language across replies, fence late tasks and acknowledge cancellation; failed note mutations retain input in one kit dialog. XP projections retain only the current source, with weak view bindings; each depth job owns one cancellable wait/push, and source change releases jobs/editors. Verification measures 32 navigation items, one editor, and zero old XP projections across 100 same-id hash replacements. Guards: `test_frontend_paper_report_reader.py`, `test_frontend_paper_notes_deepen.py`, `test_visual_paper_report_reader.py`.

**Reading/Review model picker — Problem:** actions delegated on `document` share their opening click with the outside-dismiss listener; `stopPropagation()` cannot silence listeners on the same node. **Decision:** dismiss only clicks outside `.paper-report-model-picker`, let selection/toggle own dismissal, and close the sibling menu when opening. Keep model availability and defaults on the shared model projection. **Alternative rejected:** `stopImmediatePropagation()` would suppress unrelated document actions. Guards: `test_frontend_paper_model_picker.py` exercises the production action registry; `test_visual_paper_model_picker.py` repeats SVG-descendant selection in both reading views.

The reading experience projects one canonical experience manifest from report state. Section anchors are proposed by the model but resolved deterministically against the stored document. Cost/progress comes from recorded task/model usage, not a client estimate. “Deepen” is an explicit bounded task that starts from a resolved section; it does not hide a second report inside the first response. Localized metadata uses language-qualified semantic keys rather than duplicating the source record.

Podcast generation separates structured spoken script, deterministic formula, figure, and terminology validation, optional critic repair, TTS, audio assembly, and artifact publication. Script draft/revision/critic calls propagate task cancellation and use the finite production 429 budget. Short/full scripts admit at most 24/64 segments and 160 synthesis chunks; segment calls start on demand behind the fixed `TOFU_PRODUCTION_TTS_FANOUT` idle-reuse hint (4, hard ceiling 8), stop new submission after failure/abort, and retain at most 32 MiB per part / 192 MiB before ordered assembly. Motion-video topic/report scripts and scene authors likewise use two hard-error slot attempts plus the finite 429 budget; task-backed calls propagate cancellation through request waits and transient backoff. Director mode adds exactly one contrasting draft and at most one bounded critic after both deterministic gates; standard remains the one-call control, and mode changes checkpoint/dedup identity. Motion narration reuses the TTS fan-out for at most 16 scenes / 64 chunks, rejects scenes over 60 seconds or incompatible provider WAV parameters, removes failed partials, and binds text/timing/settings plus bounded file hashes in the immediately persisted resume manifest. Motion stock preflight admits at most one request per scene, 16 MiB per image or 32 MiB per video, localises bytes inside the job lifecycle, and writes bounded public attribution without credentials. Slide outlines/authors/QA use the finite text-model policy; independent pages start on demand and only exact authored YAML with bounded size/hash plus zero-LLM validation resumes. Image preflight submits every eligible image on demand behind the fixed `TOFU_PRODUCTION_IMAGE_FANOUT` idle-reuse hint (4), with two hard attempts, finite 429s, six-image/20-MiB bounds, while caller and streamed remote images are capped at 20 items/40 URLs and 192 MiB per channel with exact crash caches. Invalid scripts never reach TTS; a partial audio file never becomes the published podcast or narrated video.

Ordinary server registration keeps only report, podcast, deepen, QA, translation, and recommendation task authorities; engines load on requests. A startup interruption sweep may load the podcast worker shell, but the LLM script and TTS/audio stages remain dormant until generation reaches each stage. The arXiv fetch/search routes retain only a lightweight typed query failure and patchable call seams; XML/Atom parsing, search activation, and HTTP title lookup load on the first real request. Review route registration resolves venue/prompt metadata but leaves deterministic review text processing and the shared language-detection cascade dormant.

The same `POST /api/paper/fetch-arxiv-stream` route also ingests a direct public PDF URL (any http(s) link whose path ends in `.pdf`). The landing input classifies arXiv reference vs PDF link vs title query and routes the first two through this one stream — a PDF link is never title-searched. `lib/paper/pdf_url.py` (lazily imported, like the arXiv seams) owns the structural check, a deterministic content-keyed cache name (`pdfurl_<sha256-16>_<basename>.pdf`), and a best-effort title probe (metadata `/Title`, else filename stem). A PDF link normalizes `arxiv_id` to `''` at every SSE stage and in the persisted row (never `null`), and downloads through the same SSRF-guarded `http_get` seam and byte ceiling as an arXiv fetch. Browser contract: a pasted PDF link emits exactly one `fetch-arxiv-stream` POST and zero `search-arxiv` calls (locked by `tests/e2e/test_e2e_journeys.py::test_paper_landing_pastes_direct_pdf_link_to_fetch_stream`).
### Report event projection

**Report metadata projection — Problem:** SQL second-pass replacement and
accumulation repeated the same usage/cost calculation. **Decision:** the
standard-library-only `lib/paper/report_metadata.py` owns token field mapping
and aggregation of recorded component costs. Failed-write hook projection uses
the same reducer and prices only the new stage. SQL handlers keep validation,
owner-filtered row locks, writes and idempotency. **Alternatives rejected:**
calling a storage handler from a worker crosses the authority boundary;
re-pricing total tokens loses the prices recorded for individual stages.
Zero recomputation overwrites a prior derived cost instead of leaving the old
amount visible; an absent, unpriced total stays absent. The native Rust reducer
uses the same rule. Verify metadata projection, missing/refused writes, atomic
second-pass contracts, replay and reopen across SQL and both native transports.

**Report publication — Problem:** Stop accepted during post-generation audits
could still be followed by a cache write, title mutation and postpasses; another
finish could also retire a task while its report was being stored. **Decision:**
`report_engine/_publication.py` owns repository confirmation and the subsequent
title/enrichment fields. The worker invokes it through the shared
`TaskRuntime.finish(commit_result=...)` claim: cancellation accepted first skips
publication, while a claimed commit rejects competing Stop/finish and leaves
polling available. Execution resources settle before publication; a failed
commit preserves its exception and uses the existing worker error path. Only
confirmed `done` tasks start optional postpasses. Request-local reports keep
their cache/title isolation. **Alternatives rejected:** another pre-write check
still races; a paper-local lock duplicates terminal authority; treating artifact
refusal as pending terminal durability changes the existing failure contract.
Verify report publication races, artifact integrity and shared completion tests.

**Report postpass ownership — Problem:** three worker-level wrappers duplicated
the request-local gate and best-effort policy; browser report adoption also
wrote unrelated library metadata from a potentially stale local entry.
**Decision:** `report_engine/_hooks.run_report_postpasses` owns the ordered
Insight, TermFill and Checkpoints calls. The worker retains successful terminal
admission and request-local isolation; each hook retains its own gate, model
invocation, additive artifact and cost projection. A phase failure leaves the
published report intact and permits later phases; process-control exceptions
propagate. Resolve phase inputs and the checkpoint port when that phase starts.
Browser lookup/replay and confirmed title adoption only project server facts;
explicit user edits still persist through the library owner.
**Alternatives rejected:** separate wrappers can drift; eagerly preparing all
phase inputs lets one failed preparation skip unrelated passes; writing a
report read back through the library can overwrite newer titles or folders.
Verify ordered postpass faults, publication isolation, compiled report adoption
and the report/review browser timeline.

**Report metadata presentation — Problem:** initial article rendering, reading
extensions and polling used separate paths. An unchanged completed body could
hide metadata received only in a later snapshot. **Decision:** the typed
`report-article/metadata.ts` owner renders recorded model/cost/token fields and
reconciles only the article's completion tag. Both initial and repeated paints
use it; canonical event projection retains active-paper ownership, and Deepen
imports the same renderer after its original source/lifecycle fence. Equal DOM
output retains the tag and all article interaction nodes. Formatting continues
to use recorded costs and the existing currency owner, never new pricing.
**Alternatives rejected:** another optional reading-XP callback keeps snapshot
and event behavior separate; forcing whole-article repaint for metadata alone
discards user interaction state. Verify currency/escaping parity, unchanged
replay identity, late Deepen sources and both event/snapshot browser delivery.

**Report body ownership — Problem:** the worker kept streamed text, provisional
tool-round drafts and the terminal response in separate closure variables,
mixing their convergence rules with publication. **Decision:**
`report_engine/_body.py` owns this per-report projection and emits the existing
round-labelled deltas and draft resets through the worker's event port. The
clean terminal response remains authoritative before enrichment/persistence;
empty terminal content fails without promoting streamed prose. The worker
retains usage, model/tool dispatch, post-processing, abort/error settlement and
repository confirmation. **Alternatives rejected:** another agent loop would
duplicate execution authority; relying on accumulated callbacks would persist
retry duplicates; merging report and QA settlement would change stop behavior.
Verify complete-worker projection, abort, dedup and artifact-integrity tests.

**Report Markdown repair — Problem:** weaker models break the prompt's
formatting rules: they wrap the whole report in a ```markdown fence (after the
preamble strip only the orphaned closer remains, rendering an empty code box),
append reader-addressed closing remarks, and put LaTeX inside backticks.
**Decision:** `report_engine/_normalize.py` is a pure, zero-LLM pass the worker
applies to ordinary (non-review-family) report bodies right after the preamble
strip; it unwraps the outer fence, drops trailing closing remarks, and turns a
backtick span into `$…$` only when it holds a known LaTeX math command or
`_{`/`^{` and no code signal. `\(…\)`/`\[…\]` are left alone (both renderers
support them) and fake image targets stay with `images/injection.py`.
**Alternatives rejected:** a renderer backtick→math heuristic garbled real
code for every surface (removed from `prepare-source.ts`); prompt-only rules are
ignored by the models this targets. Verify
`tests/paper/test_paper_report_markdown_normalize.py`.

**Output-cap continuation (report, Q&A, Deepen) — Problem:** a no-tool round
that ends with `finish_reason == 'length'` (the model's output cap after
`_clamp_max_tokens`) was published as if complete, so models with small output
caps silently lost the final sections; Q&A and Deepen also passed private
`max_tokens` caps (8000/16000) below many models' native limits.
**Decision:** `lib/paper/length_continuation.py` is the one policy. All three
workers pass `OUTPUT_TOKEN_CEILING` (128000, clamped by dispatch) and install
`length_continuation_hook`, which appends the partial answer plus
`prompts.length_continuation_prompt` and continues the shared loop;
continuation deltas stream normally. `LengthContinuation` makes the terminal
text the joined partials plus the final response (`join_length_continuation`:
exact seam join, dropping only an exact repeat of the cut line); the report's
`_body.py` adopts it as the terminal body, and Q&A/Deepen publish it (with a
`delta_reset` convergence when a seam was deduplicated). There is no continuation cap: the loop
ends when the model finishes, on Stop, or when a continuation adds no visible
text (the body as generated is then published). Review/rebuttal documents keep
single-round behaviour. **Alternatives rejected:** a fixed continuation count
is a tuning knob; adopting only the last message would discard earlier parts;
fuzzy overlap matching needs a similarity threshold; per-engine copies of
the join/continue logic would drift. Verify
`test_paper_report_length_continuation.py`,
`test_paper_qa_deepen_length_continuation.py` and the body-projection suite.

**Premature stream close (report, Q&A, Deepen) — Problem:** a provider
stream that closed before its finish frame (live: kimi-k3, gemini-3.6-flash)
returned a typed `premature_close` result, and the chassis' adoption check
raised `UnverifiedProviderStreamError`, failing the whole task, while chat
recovers the same cut. **Decision:** the three workers install
`length_continuation.premature_close_recovery_hook` as the chassis
`retry_bonus`. It detects with the shared `agent_loop.detect_premature_close`
(the typed stream state: anything but `provider_finished`/`client_aborted`).
A cut no-tool round that already carried answer text is continued exactly
like an output-cap cut; an empty or tool-call round withdraws its streamed
draft and resends the unchanged request, as chat does. The chassis'
`DEFAULT_MAX_RETRY_BONUS` bounds both, and an exhausted budget still fails
honestly. **Alternatives rejected:** a paper-local retry count or backoff
(a second recovery owner and a tuning knob); always regenerating, which throws
away a long partial report. Verify `test_paper_premature_close_recovery.py`.

**Problem:** the retained report presenter mixed rendering with event mutation,
sequence deduplication and push teardown; releasing its task subscription also
removed sibling listeners. **Decision:** `report-events.ts` owns typed stream
state, chat-shaped tool/segment projection and report-specific publication ports.
`report-runtime.ts` attaches push and polls through the existing
`push-transport.ts` owner, with exact-handler teardown. Polling remains the
terminal authority; cancellation keeps partial output without publishing it.
The temporary presenter adapter supplies active-paper, cache, venue, title,
error and reading-experience ports, and disappears with those remaining view
owners. Draft resets retain thinking, final prose appears once, and tool
progress keeps its existing 100,000-character bound and 25,000-character tail.
**Alternatives rejected:** another task transport or sequence gate duplicates
ownership; flattening QA/report/virtual-user postpasses would change publication
and error semantics. Moving existing progress policy is not a new capacity rule.
Verify co-located event tests, compiled report/push lifecycle contracts and the
real-browser report/review inline timeline, including transport negative controls.

## Translation

**Candidate quality ownership — Problem:** one retry loop mixed transport
recovery with repeated quality feedback and acceptance policy, making a new
content check easy to give a separate budget or inconsistent cache behavior.
**Decision:** `lib/translate/engine/_engine.py` owns dispatch, the shared failure
counter, deadlines and final commit; `_candidate.py` assesses one result and
applies feedback/refusal effects; `_quality_checks.py` owns pure ordered checks.
Empty exhaustion, optional partial acceptance and typed content refusal retain
their distinct outcomes. Provider feedback and refusal-store errors propagate;
audit/status notifications remain best effort. Quality timing ends with each
assessment. General text and paper translation use the same engine; paper
slicing/publication stays with its existing owner. **Alternatives rejected:**
separate retry loops per verdict (multiply paid attempts), a second paper
translator (duplicate policy), or merely moving the repeated branches to a new
file (retain inconsistent extension points). Specs:
`tests/translate/test_translation_quality_boundaries.py`,
`tests/paper/test_paper_translation_budget.py`.
The SDK agent entry accepts `text`, `source_lang`, and `target_lang`, and forwards language options to the same asynchronous translation executor as the browser. It rejects invalid option types before task creation. A per-request `model` override is unsupported and returns HTTP 400 explicitly; the route does not advertise or silently ignore a model selection that the executor cannot honor. Translation retains its configured provider policy.

The shared work lane starts independent translation and whole-PDF jobs on demand. Fixed worker hints size only idle reuse; local task queues and translation-provider calls have no count admission quota. Fresh PDF results remain available for their retrieval TTL rather than being evicted by a burst. Actual provider health/billing policy, request deadlines and ownership remain authoritative. The lane detaches cancelled not-yet-picked-up jobs under its scheduler lock, then invokes Future callbacks after releasing that lock. Removed jobs complete the executor cancellation notification handshake, so `wait()` and `as_completed()` observe their terminal state even though no worker will consume them. Direct Future cancellation and lane shutdown use the same notification owner; cancellation racing worker pickup is counted once.

An explicit provider input-policy rejection ends the translation chunk on the
first verdict and preserves the provider error. The translation engine uses
its existing deterministic failure path. Retrying at the chunk level repeated
the same input after dispatch had already stopped and hid the provider's
verdict behind a generic translation error.

Translation separates language/direction detection, segmentation, LLM work, validation, and durable commit. Segment caches key canonical content plus source/target language and relevant policy. A refusal, wrong-language result, truncated, over-generated or dropped-identifier result is invalid and never cacheable. Literal `<think>` mentions in source documents are protected placeholders; only a leading MiniMax reasoning wrapper is stripped from a completion so a documented tag cannot truncate the rest of the translation. Incremental idle retirement and terminal consumption atomically close queue admission; late finalizers are rejected so the coordinator uses its whole-turn fallback instead of acknowledging work without a consumer.

**Truncation tail — Problem:** on 2026-11-19 an EN→ZH assistant reply stopped
mid-link after 298 of 632 source characters (`…\n\n[`). That length is 47% of
the source — just above the 45% soft floor — so the ratio floors accepted it
(their mid-sentence branch only bites below that floor); the whole-turn worker
committed it and the transcript rendered a bare `[` where the rest of the
message should be. **Decision:** `_split._ends_in_open_link` is a
length-independent structural check inside the existing truncation verdict: an
output that ends between a Markdown link/image `[` and its `]` is `truncated`
unless the source ends the same way. It shares the content budget, provider
feedback and model exclusion of every other truncation
(`finish_reason=length`, short hard floor, short + mid-sentence), so the retry
lands on another model and, on exhaustion, keeps the existing accept-partial
(whole-turn) or `TranslationContentRefused` (artifact) policy. **Alternatives
rejected:** raising the soft floor (another tuned knob, and the production miss
was half a character); requiring balanced brackets anywhere in the body (a
faithful translation may split or merge links); hiding a dangling `[` in the
renderer (the translation is still missing its tail). Spec:
`tests/translate/test_translate_midsentence_truncation.py`.

**Identifier preservation — Problem:** on 2026-11-09 input auto-translation of a user message that began with a conversation ID returned a fluent English question without the ID; every guard accepted it, so the agent never saw the one identifier it needed. Assistant-output translation can drop commit SHAs, task IDs, paths and URLs the same way. **Decision:** after every existing check accepts a candidate, `_quality_checks.py` requires each source identifier to appear in its NFKC form (subscripts such as `H₂O` and full-width characters keep `H2O`), ignoring ASCII case and Markdown backslash escapes. A miss is the `dropped_identifier` content failure: its reason names the missing tokens, and it shares the content budget, provider feedback and model exclusion of the other content failures. The identifier set is structural, with no threshold: a URL (`scheme://` plus `[A-Za-z0-9_./:#-]`), or an ASCII word (maximal `[A-Za-z0-9_]` run) that contains an underscore or whose letters and digits interleave (commit SHAs, random conversation and task IDs, UUID groups). A single letter/digit boundary (`100ms`, `3rd`, `5G`, `H100`, `Q3`, `Fig.1`), `x`-joined dimensions (`1920x1080`), words without digits and plain numbers may be re-expressed by a faithful translation and are not identifiers; `⟦NT_N⟧` placeholders stay owned by notranslate re-attachment and segment-batch validation. Exhaustion raises the typed `TranslationContentRefused` and writes a refusal marker, never a positive cache entry, so callers keep the original text: the accepted-input worker, steer/queued sends and the headless API send the authored text with a `failed` input verdict; the whole-turn worker records `_translateFailed` and commits no `translatedContent`; previews and segment enrichment leave the block untranslated; `/api/v1/translate` answers 502 `content_refused`; and a paper slice fails its paper task. **Alternatives rejected:** treating any letter-plus-digit run as an identifier (refuses ordinary output translations such as `100ms`→`100毫秒`, `3rd`→`第3`, `Fig.1`→`图1`, `24-hour`→`24小时`); a length or occurrence threshold (a tuned knob that still misclassifies); accepting the lossy candidate with a warning (the receiving agent still acts on the wrong target); re-inserting missing tokens (guesses their position and meaning). Residual risk: interleaving numeronyms and compound quantities (`e2e`, `i18n`, `1h30m`, the `09T12` of an ISO timestamp) count as identifiers, so a translation that re-expresses them is retried on another model. Specs: `tests/translate/test_translate_identifier_preservation.py`, `tests/translate/test_translation_quality_boundaries.py`.

**Reasoning off — Problem:** only the non-streaming `smart_chat` path disabled reasoning, and only by its default. The streamed whole-turn path and strict-model calls sent no reasoning intent, so the reasoning-effort wire used the model's declared default rung. The cheap tier includes kimi-k3.1-pro, which always thinks, and it ran at `max`: a 3,236-character reply took 92 s to first content and 105 s in total. **Decision:** every translation dispatch passes `thinking_enabled=False`. Models that can disable reasoning turn it off; models that cannot fall back to their lowest rung (`low` for Kimi K3, or an enabled thinking control when the destination has no
disable control). **Alternatives rejected:** excluding thinking models from translation (most of the cheap pool are thinking models with an off or low rung); an explicit `lowest` depth (would keep reasoning on for models that can turn it off). Spec: `tests/translate/test_translation_reasoning_off.py`.

**Fast model preference — Problem:** every translation dispatch asked for the `cheap` tier and let the picker rotate across it on 429s. Cheap is a price bracket, not a speed one: on 2026-11-11 it mixed 142 tokens/s flash models with always-reasoning kimi-k3.1-pro (median 13.6 s per call, 10.7 s to first content) and a deepseek-v4-pro route at a 42 s median, and gateway 429s on the fast models pushed translations onto the slow ones. **Decision:** `_dispatch_translation_candidate` passes `prefer_fast=True` on every path (stream, strict and non-strict chat). Eligibility stays `cheap` with its unchanged fallback; among non-cooling candidates whose Model Artificial Analysis measures as `fast` ([MODEL_REGISTRATION.md](../MODEL_REGISTRATION.md), measured speed) the dispatcher takes the soonest-admissible shared-contention gates, then the highest Intelligence Index (unscored last), then the ordinary score across that Model's slots. Without fresh AA evidence for a Model, its measured route throughput decides whether it is fast. A rate limit rotates the next attempt to another Model before another key of the same Model, and a fresh dispatch steps around a Model other requests are being rejected on ([llm_io.md](llm_io.md), model rotation on rate limits), so the upstream-429 budget spans Models instead of one saturated family's keys (2026-11-12: key rotation spent 8/8 on Gemini keys in three seconds while other `cheap` Models served). A cooled or rejecting fast tier, an explicit model and a provider pin keep ordinary selection, so the preference can delay a request only by a fast gate's probe interval and never parks it; optional previews that would wait on a fast gate defer through the existing shared-contention path. **Alternatives rejected:** requiring `fast` as a capability (a cooled fast tier would park translation instead of using the remaining pool); dropping slow models from translation (they stay the last resort); a translation-local model list (a second routing authority that ages). Specs: `tests/llm_dispatch/test_dispatch_fast_preference.py`, `tests/llm_dispatch/test_dispatch_model_rotation.py`, `tests/translate/test_translation_fast_preference.py`.

**Whole-document budget — Problem:** the terminal translation of a settled answer is ONE provider call, but its total budget was a flat 90s while the same call authorized a 180s transport timeout for large inputs. On a real 7,244-character answer the provider took 23s to first content and was still streaming at 90s, so the engine aborted a nearly-finished translation and committed nothing — the reader saw "translating" and then a failure. Chunking was re-measured and rejected again: two-way parallel halves took 78s and four-way took 96s wall against 28s for the single call, because the extra concurrent requests contended for the same cheap tier and rotated onto 429 fallbacks (77s and 84s single-chunk dispatches). **Decision:** derive the total budget from the same size table that picks the attempt timeout (90s floor, 2x the attempt timeout above it, engine 600s ceiling), classify a retryable transport failure (`ResponseReadTimeoutError`) as transient instead of deterministic, and publish the streamed deliverable translation under the stable `text:terminal` block id so the pending turn renders it while it arrives. Measured on the same answer: 28s end to end, 26s of which is provider time-to-first-content — the remaining latency is provider queueing, not local work. **Alternatives rejected:** fanned-out paragraph batches (measured slower), a flat longer budget for every size (parks a worker on a stalled provider), and committing an aborted prefix (would persist a half answer behind `_translateDone`).

**Deadline classification — Problem:** a long settled turn spends its enrichment ceiling on the first sequential batches, and every later batch used to be dispatched with a zero deadline. The engine then gave up before any dispatch and raised the same `ValueError('Empty translation result…')` as an empty model reply, so never-sent segments were logged as failed batch dispatches. That ValueError also hid deadline aborts behind `last_err=None` and projected as an `internal` task error. A deadline that expired right after a guard rejected a candidate returned and cached the refused candidate as the translation. **Decision:** the engine accepts only an explicitly accepted candidate. When the caller's deadline ends the loop it raises `TranslationDeadlineExhausted` (a `TimeoutError`) carrying the dispatched-attempt count, where zero means "not dispatched". Whole-turn settlement projects it as retryable `timeout`, and segment enrichment admits calls against its pass budget instead of dispatching remnants. **Alternatives rejected:** keeping the ValueError with a better message (callers still cannot branch on it); raising the 180s ceiling (long turns would still exhaust a larger budget, and it parks a lane worker for longer); dispatching small remnants (a 3s non-stream read timeout fails by construction).

**Preview deadline — Problem:** incremental previews and terminal reasoning shared one flat 30s budget (60s distributed). From 2026-10-20 to 10-25 it cut 724 previews (WARNING logs; 570 sized from their settled transcripts); 213 had lost 20s of the 30s to one silent slot's fixed response-header wait, leaving the rotated slot 10s. In the retained per-attempt timelines (2026-10-24 07:19 to 10-25 01:14) the miss rate grew with the source (2% under 500 characters, 9% at 0.5-2k, 14% at 2-4k, 24% at 4-8k, 76% at 8-16k, every preview above 16k); of those 102 misses, 48 were healthy streams still producing at the cut and 54 were reasoning models with no visible content yet. A cut stream was also counted as a dispatch failure (`1 dispatch fails, last_err=dispatch error`), blaming a healthy provider. **Decision:** the knob is the floor (45s personal, 60s distributed) of a size-derived budget: one response-header bound plus 1s per 180 source characters (the slowest decile's ~100 output chars/s at the p90 0.55 output/source ratio), capped at 120s and computed from constants only (`fixed` class, no hardware input). Every attempt's header wait is at most half of the remaining budget, so a silent slot can no longer starve its replacement; budgets of 40s or more keep the full 20s bound. A stream stopped by the caller's deadline is a deadline stop, not a dispatch failure. Replayed on the 724 misses, the sized ones get 45s (283), a size-derived budget (238) or the 120s cap (49), and every header-starved replacement attempt gets 25-100s instead of 10s. In the timeline window, all 44 cut streams of known size finish inside the new budget at their observed first-content time and the model's median output rate (38 at its slowest-decile rate and the p90 output ratio); the 54 still-thinking cases gain 15-90s (outcome not observable in logs); 92% of successful previews stay at the floor. **Alternatives rejected:** one larger flat deadline (still cuts every 16k+ source while holding small stalled previews longer); the terminal size table (90-360s budgets a deliverable, not optional enrichment); a shorter header bound for every caller (cuts the 2.5% of healthy headers that arrive after 15s even when the budget affords them).

**Preview circuit recovery — Problem:** three consecutive preview misses retired previews for the rest of the turn, and each missed block stayed in the source language until settlement. The 2026-10-27/28 logs hold 7 preview circuit trips; after 5 of them another task's preview succeeded within 3–28 s, so the provider was serving again while the tripped turns stayed untranslated (the other two waited 191 s and an idle overnight 6,412 s). The same logs record 112 incremental translation failures, 52 of them upstream 429s after the single allowed attempt and at least 39 deadline expiries; no failed preview block was retried while its turn ran. **Decision:** three consecutive misses of one preview kind (narration or reasoning, counted separately; see Live per-segment previews) pause that kind's previews for 60 s, doubling per failed probe up to 600 s. The pause lives in task-local state on the monotonic clock, so idle worker retirement cannot reset it. After a pause the next block of that kind probes the provider; a success clears that kind's failure count and pause. A failed block, and a block submitted or dequeued during a pause, keeps its source in a task-local anonymous file and re-enters the queue behind the next accepted submission, with at most three provider attempts per block. A newer submission of the same block supersedes its deferred source. Terminal handoff and cancellation release deferred sources; the settled-turn enrichment pass still translates any block left without a preview. Terminal reasoning keeps its own budget and never moves the preview circuit. A shared-contention deferral before transport retains the exact source without consuming the block's provider-attempt budget or advancing the failure circuit; a typed shared-contention rate limit consumes one attempt, but both forms pause that preview kind through the dispatcher's supplied retry time and log one INFO degradation rather than repeated WARNINGs. A later accepted submission re-admits deferred sources only after that pause; terminal reasoning and the deliverable retain their ordinary wait and retry policy. **Alternatives rejected:** retiring previews for the turn (most trips were transient); retrying at once in the worker (repeats a rate-limited call while the provider is still saturated); a timer or sleeping worker per paused task (holds a thread through tool waits, which the idle-lifetime decision removed); unlimited per-block retries (keeps paying for blocks the provider rejects). Specs: `tests/translate/test_incremental_preview_retry.py`, `tests/translate/test_incremental_preview_rehydration.py`.

**Accepted-input translation — Problem:** the turn command translated the authored input inside the command (owner decision 2026-11-25), so a slow provider held the browser's send command: on 2026-11-26 a 40 s translation deadline made `POST /turns` 40.4 s SLOW, the client send deadline expired first, and the ConversationSync stream retried and reconnected. Deferring the translation naively would rewrite model-visible input after a request had read it. **Decision (owner decision 2026-11-26):** the command persists the authored input at once (`build_user_msg_from_payload(..., translate_input=False)` in `lib/conversation_sync/runtime.py`) and returns. The accepted attempt's worker translates it at entry, before `run_task` builds or dispatches any model request (`lib/tasks_pkg/input_translation.py`), then records the unchanged input verdict (`originalContent`/`_translateDone`, or `_translateFailed`) and the request account binds to that settled revision. A steer has no attempt entry of its own: the running Turn translates it at the model injection boundary (`lib/tasks_pkg/orchestrator/_swarm_inbox.py`), and a failure stays visible on the delivered steer card. The wait moved from the HTTP command to the worker; no model request reads the input before the verdict, so the provider prefix stays stable. **Alternatives rejected:** raising the client send deadline, adding retries, or raising the translation timeout (all only postpone the same disconnect and are owner-forbidden); letting the first request read authored text while a later verdict rewrites it (prefix-cache miss and a Stop can lose the translation); translating only from the next Turn (the model still reads authored text). Specs: `tests/conversation/test_command_input_translation_async.py`, `tests/conversation/test_turn_create_translation_latency.py`, `tests/tasks_pkg/test_input_translation_worker_entry.py`, `tests/tasks_pkg/test_steer_translation_at_injection.py`, `tests/translate/test_send_translation_lane.py`.

**Live per-segment previews — Problem:** each assistant segment should be translated as soon as it finishes generating, so the reply is already translated when the turn ends. Three paths broke that. A fixed 256-character floor (`TOFU_INCREMENTAL_TRANSLATE_PREVIEW_MIN_CHARS`) silently skipped shorter narration: in one measured running turn only the first narration segment (284 characters) got a preview, while 19 others (56–197 characters) stayed in the source language until settlement. Narration (`text:` keys) and reasoning (`thinking:` keys) shared one FIFO and one consecutive-failure circuit: on 2026-10-31, 120 of 121 preview failures were reasoning blocks and caused 31 pauses that also deferred narration, whose deferred blocks re-queue only behind the next accepted submission. Completion submitted the final reply once more as a preview keyed `text:<attempt>:llm-N`, but the reply's projection segment is `text:terminal`, so that paid preview was never shown or stamped while the durable whole-turn job translated the same reply again. **Decision:** the floor is deleted with its launch setting, so every completed narration segment costs exactly one preview call (19 more calls in the measured turn). The backlog hands out the oldest pending narration before any reasoning; each kind stays FIFO and repeated keys still coalesce. Narration and reasoning keep separate failure counts, pause windows and deferred retries with the unchanged constants above, so a reasoning failure never pauses or defers narration and vice versa; reasoning is still translated because the UI renders it. Completion submits no translation: the durable whole-turn job, which already streams under `text:terminal`, is the reply's single translation, and settled-turn enrichment excludes the deliverable segment. **Alternatives rejected:** a lower floor (still an arbitrary cutoff whose benefit exists only at a tuned value); batching short narration into one call (holds each segment until a batch window closes and adds a window knob); a second queue or worker per kind (another thread per turn for the same provider, where handout order in the existing buffer suffices); dropping reasoning previews (the UI renders reasoning); re-keying the completion submission to `text:terminal` (two writers stream one block and the reply is still paid twice). Specs: `tests/translate/test_incremental_translate.py`, `tests/translate/test_incremental_preview_retry.py`, `tests/translate/test_terminal_translate_durability.py`, `tests/tasks_pkg/test_native_completion.py`.




**Completed-segment handoff — Problem:** five-minute idle retirement discarded validated preview translations, while whole-turn provider failure prevented reconstruction. **Decision:** the existing task-local preview state retains only completed source/translation pairs across worker retirement, under the same Turn call ceiling (32 preview entries on the reference personal profile, plus one terminal reasoning block). Sources are bounded at 32,000 characters, outputs at twice that; 33 maximal pairs retain at most 3,168,000 text characters, not the full task or an idle thread. Idle retirement best-effort commits only to a settled, owner-scoped Turn; a live Turn or transient write failure keeps that bounded cache for terminal handoff without another provider request. Stable attempt-scoped block IDs plus source equality are rechecked on every CAS retry, so edited/replaced blocks never receive old cached translations. Empty or already-translated deliverables still hand off cached segments. Finalize transfers the cache and cancellation invalidates it even if the queue already closed. **Alternatives rejected:** extending worker TTL retains threads for tool waits; editing live Turn projections bypasses executor authority; retaining an unbounded global cache or depending on whole-turn success recreates the loss. Live previews remain reconstructible, not durable-before-visible; process restart uses the owner-scoped bounded boot sweep (32 recently active conversations, seven-day age, up to 16 missing translations each), not the volatile cache. An unavailability verdict (`timeout`/`no_slot`) is not re-spawned by the boot/open sweep: that attempt already waited out a full provider deadline, and the reply's Translate action remains the manual retry (2026-11-26: re-sweeping a dead route left 30 translation, 104 provider and 75 sync carriers active while ordinary reads timed out). The same per-conversation sweep is admitted, debounced and detached (`schedule_translation_recovery`), when its owner opens the conversation (`GET /api/v4/conversations/<id>/sync`) or keeps reading it (a successful `POST .../turns/<turn>/perception`: a tab that stays on a conversation follows live events and never re-reads the snapshot). Settled-turn enrichment excludes translated/target-language/protected/cache hits and batches 16 segments or 6,000 source characters per call. Whole-turn success commits before task settlement; whole-turn failure records its durable `_translateFailed` verdict and terminal error first. The verdict is projected as `translation.sendFailure`; a reply's finish footer shows it as a `translation-failed` tag (the recorded cause as its title) until a retry is pending or a translation is available, and the reply's Translate action is the manual retry. Either outcome may then re-admit independent narration/reasoning enrichment behind the owner's existing bounded translation queue, with no independent durable lifecycle. Explicit abort and identity-invalid work do not schedule it; queued enrichment skips a Turn that has resumed generation. A segment-only commit never creates `_translateDone`, clears `_translateFailed`, or converts the failed task to success. It receives one work-scaled wall budget (15s floor, +1s per 80 source characters, 180s ceiling), the configured upstream-429 budget per call bounded by that same wall clock, and immediate-only shared-contention admission. The pass's first provider call always runs (the floor may sit below the header bound); a later call starts only while the remaining budget still funds the engine's 20s response-header bound. Work the budget cannot fund, or that the engine's typed deadline stop cuts mid-call, is counted in one INFO summary as skipped (not dispatched / cut at the deadline), never as a dispatch failure, and a later pass may translate it. Saturation may drop it; only a provider response that damages placeholder order/ownership may fall back to isolated validation, while dispatch/capacity failures skip the optional batch without fan-out and can never change the whole-turn task from success to failure. General, PPTX, settled-turn whole-output, and paper translation share one owner-fair lane (personal resource-probed root capacity (1..48 workers)/4..32 pending; distributed 16/128; idle retirement 60/600 seconds). The worker value FIFO-caps active MT/LLM calls across that lane, synchronous send work, and incremental accumulators; the queue value also caps provider waiters, with retryable fail-fast saturation and no local redispatch. Cache/identity/protected fast paths take no slot. Tasks remain `pending` until entry and queued abort frees capacity. A dispatch allows 4..8 actual rate-limit responses in personal mode (16 distributed, hard ceiling 64); capacity polls are free, exhaustion stops the workflow and later paper chunks. Non-terminal incremental previews additionally yield before transport to an already-active shared-contention gate; their call count, per-kind consecutive-failure circuits (three misses of narration or of reasoning pause that kind's previews; see Preview circuit recovery) and deferred retry sources live on the Task/Turn across idle accumulator retirement, while terminal reasoning, final/send translations, and interactive Agent dispatch retain their ordinary user-cancellable wait policy. Each LLM translation candidate also enters request-local strict billing-stop admission. A recorded key-wide 402 or matching model quota stop wins over a persistent manual-ON override for this optional work only; it cannot be last-resort promoted or bypassed through `smart_chat`'s direct default-key fallback. Healthy sibling models/providers remain usable, while a wholly rejected pool terminates before an upstream request, 300-ms cooldown poll, outer backoff, or per-segment fallback fan-out and projects as retryable `no_slot`/503. Attended Agent calls retain the ordinary Settings user-supremacy contract.

**Recovery sweep reads — Problem:** the open/perception-path sweep (`sweep_conversation_translations`) walked the whole history through `iter_turns_newest_first(light=True)`, deriving stable segments for every settled Turn only to read its translation verdict. On 2026-11-13 a native capture of the production API host during a 5 s LoopWatch stall showed the GIL holder on the translate-recovery worker in `gc_collect_main` inside that derivation (`_stable_block_ids` <- `public_turn_with_stable_segments`). **Decision:** the sweep reads `iter_turn_translation_states_newest_first` (`lib/turn_lifecycle.py`): the same pages and lanes, each row reduced to identity, status, actor and `projection_translation_state`, which `lib/turn_projection_patch.py` defines as exactly the `content` and `translation` of `normalize_projection_document`, including legacy `translatedContent`/`_translateDone`/`_translateError` folding. Verdicts, bounds and the per-conversation debounce are unchanged. Measured on a 300-Turn conversation with 24 tool rounds per reply (`benchmarks/conversation_change_page_stall.py --sweeps`, 600 stored rows, 168.7 MB, two alternating pairs): derivations per sweep 600 -> 0 and CPU p50 457-726 -> 260-269 ms; GC collections per sweep (129/12/0) and peak traced memory (~55 MB) are unchanged, because decoding the whole stored history dominates the sweep's allocation. **Alternatives rejected:** stopping at the newest already-translated Turn can skip an older failed one, which recovery exists for; normalizing whole projections still copies every round. A light page read (a projection field subset in both storage authorities) would remove the decode; it is a storage contract change left to the storage owner. Specs: `tests/translate/test_translate_sweep_light_reads.py`.

Paper and general translation share validation/cache/MT primitives but keep distinct provenance stores. Paper work packs 8,000-character semantic slices under 1,000,000-character, 128-slice, and two-hour ceilings; validated output stops at 2,000,000 characters/4,000,000 UTF-8 bytes, chunks retain only progress plus replay deltas, the browser renders the complete artifact once, and terminal polling carries either its done event or its caught-up snapshot rather than both. Automatic-model work may reuse cache/MT; `force` skips cache reads, while an explicit model stays strictly pinned. LLM slices fail closed on empty/no-op/wrong-language/truncated/over-generated/dropped-identifier output; a rejected slice, abort, deadline, or unconfirmed owner-repository write fails the whole task. Canonical reports require a non-empty body and confirmed write; request-local experiment arms explicitly suppress that write. Measured cost evidence stays in `CHANGELOG.md`.

General-translation route registration retains only constants, pure prompt transforms, the typed refusal identity, and the shared task authority. The `lib.translate` and `lib.translate.runtime` compatibility facades resolve the LLM/MT engine, worker, incremental commit path, and PPTX translator only when that operation starts. Adding a package-level export must preserve this focused import boundary; route discovery is not authority to initialize an engine.
## Media artifacts

**Media task observation ownership.** Problem: Podcast and Video each owned a
poll/push loop, timer fields in presentation state, and private registry bridges,
so closing and reattaching a view could admit an older read. Decision:
`frontend/src/features/paper/push-transport.ts` owns one typed observation
lifetime for both media modes, including cursor/sequence replay, single read,
subscription, consecutive failures and timers. Media runtimes keep their own
event meanings and terminal decisions, including script-only Podcast completion
and preserving the current film after rejected/failed scene revisions. Closing
or replacing observation fences old success and failure continuations, including
reattaching the same task; it does not cancel durable work. The existing 1.2 s
Podcast / 1.5 s Video reads, five-failure `lost` rule and 1 s activity clock remain.
Library/session teardown imports the disposers directly; the push helpers and
internal media scheduler names no longer register compatibility services.
Alternatives rejected: moving two loops into new files preserves duplicate
ownership; sharing Report/Research terminal policy would lose their distinct
durable completion semantics. Specs: `task-observation.test.ts`, compiled media
runtime tests and `test_frontend_paper_media_ux.py` fault injection.
Binary results are artifact references with MIME type, size, owner, lifecycle, and provenance. Text companions are retained where the UI or accessibility contract requires them. Audio/video clocks begin when meaningful processing starts, not at unrelated page load or queue creation.

Motion-video quality gates operate on declared creative plans, timelines, asset briefs, subtitle geometry, and render verdicts. A render process is not successful merely because it exited zero; required output and quality contracts must pass.

The Rust media owner stages subtitle restyles for owned, completed jobs from the
silent master and published soundtrack. The publisher verifies the candidate and
checks that its source artifacts are still current under a per-job lock. Cancellation
before the durable receipt preserves the previous film and style. A publication
replaces the film at its stable path and can recover the exact film and style after
an interruption between file replacements. The lock uses one empty file per job.
The revision entry point recovers interrupted publications before it stages a new
render, checks cancellation at each codec invocation and removes its staging
files after settlement. The renderer honors the saved font directory and refuses
to publish when the codec reports missing glyph fallback. Frame extraction compares
sampled cue pixels against the silent master and requires visible ink within the
horizontal safe box before publication. The HTTP restyle route returns a child
task ID and uses the motion poll and abort routes. The Rust composition starts
the configured FFmpeg and FFprobe through the shared process-group executor.
The caller can cancel until the publisher begins its durable commit. An
unconfigured codec chain returns a service-unavailable response before accepting
a task. Live replay is scoped to the authenticated owner and tenant and stays
process-local for the original one-hour retention window. The film and style
use the durable recovery receipt independently of live replay.

The Rust initial-production owner accepts inline SRT for a silent film with
local template scenes and a separate subtitle track. When burn-in is requested,
it verifies subtitle visibility with the shared subtitle codec and stores the
initial style beside the final film and silent master. Requests without burn-in
retain their existing task IDs and can resume from their original records.
The authenticated tenant, user and exact inputs identify a sequence of
attempts. Resubmission reuses the active or successful attempt. A failed or
cancelled attempt retains its terminal record, and resubmission starts a new
attempt with its own task ID. Each attempt takes a per-job lock, so an
abandoned attempt can resume on resubmission while an active attempt keeps
exclusive control. HyperFrames renders the scenes, FFmpeg assembles
the film and FFprobe checks the scene and final video before the existing
media publication receipt installs the artifacts and marks the job finished.
`POST /api/v4/motion/videos` runs this path for inline SRT or an owned saved source with narration and
scene authorship disabled. Burned subtitles are optional. Playback and terminal
replay verify the same tenant and owner after server restart. Administrative file
options require admin scope before inspecting request-supplied paths.

The owner also accepts the saved `final.srt` or `scenes.json` from a
completed native Motion job belonging to the same tenant and user. It reads
the fixed artifact under the film publication lock and snapshots its contents
at admission. Saved storyboards supply text, timing and transitions for the
local template renderer. Each source uses the same 2 MiB text budget as
inline Motion submissions.

**Media toolchain — Problem:** rendering and frame extraction need FFmpeg with libx264 and libass, but a mandatory dependency taxes every chat-only install and adds a failure surface unrelated to chat. **Decision:** development and isolated verification resolve the declared persistent `ffmpeg` project toolchain, which tracks the current conda-forge release; released builds bootstrap a pinned `imageio-ffmpeg` wheel (`PINNED_IMAGEIO_FFMPEG`, bundled FFmpeg recorded beside it) on first use, so a future FFmpeg release cannot change shipped behavior by removing an option the code still passes. **Alternatives considered:** a mandatory `install.sh` dependency (larger install, new failure surface) and an unpinned `pip install imageio-ffmpeg` (the wheel already drifted to an FFmpeg release that removed `-vsync`, breaking real extraction until the code used `-fps_mode`).

Motion polling reconstructs the standard terminal replay page for owned jobs
with a completed on-disk manifest and published film. It checks ownership
before returning media status or passing a cancellation into the runtime.
New general film jobs record their tenant and commit the verified video
together with the terminal manifest. Polling after a restart may complete a
committed publication. A job lacking a committed receipt and terminal
manifest has no recoverable terminal result. Inline and topic submissions
reuse a matching live general film attempt in the same tenant and user scope.
When an authenticated local principal has no tenant claim, Motion uses the
selected storage authority's tenant for creation, revision, and replay.

**Continuous-film authoring — Problem:** Tofu's scene pipeline can reset the visual world at clip boundaries. **Decision:** opt in with `continuity.json` beside `index.html` to author one persistent HyperFrames/GSAP stage through the existing low-level `motion_video_check` and `motion_video_render` tools; see the [continuous-film guide](../../lib/motion_video/guide/CONTINUOUS_FILM.md). `lib/motion_video/_continuity.py` samples declared carriers' DOM identity, visibility/geometry and reverse-seek pixels in the render owner's killable worker and produces boundary contact sheets; rendering refuses failed or unavailable evidence. Opted-in renders revalidate the `index.html`/`continuity.json` digest before and after the CLI, stage one MP4 on the destination filesystem and replace the prior output only after verification; failure/cancellation cleans the staging directory. This is not an immutable snapshot of every referenced asset. Platforms lacking safe no-follow directory operations and locking return structured infrastructure-unavailable instead of weakening link protection. Bounds are 24 beats, 180 seconds and 64 KiB per plan, at most 23 fixed preview paths per project and at most one transient scratch file during a check, with reserved scratch reclaimed under the directory lock after worker settlement. No persistent pool, scheduler or idle work is added. These are sampled diagnostics, not an artistic score or a new default `produce_video` mode: ordinary scenes are unchanged and the optional `production` plugin remains opt-in. **Alternatives considered:** independent-clip concatenation cannot preserve the same stage; a separate renderer or automatic continuous direction in `produce_video` would duplicate machinery or expand the existing contract. The implementation and starter are original; no OneTake source or assets are copied. **Focused tests:** `tests/motion_video/test_motion_video_continuity.py` (unit) and `tests/visual/test_motion_continuity_capture.py` (visual).
## Failure semantics
- Unsupported/oversized/malformed input: reject before task creation.
- Page parser failure: preserve page identity and surface diagnostics; follow the declared isolation/fallback policy.
- Duplicate source: return/reuse canonical identity without duplicating state.
- Invalid model-derived content: fail the stage and retain the last complete checkpoint.
- Abort: stop publication and settle the task once.
- Artifact storage failure: terminal persistence error; do not return a dangling URL or phantom success.
## Invariants
- One PDF extraction authority and one file-router decision point.
- Owner identity is explicit for source rows, derived rows, and artifacts.
- Shipped/default Paper tool results obey 8k/24k model-visible budgets without exemptions; an explicit legacy experiment control remains bounded and request-local.
- A full-paper wire budget never removes a capability from its owner-scoped Tool Search execution catalog.
- Report/deepen in-flight reuse requires an exact model+config fingerprint; long-agent policy requests never read or mutate canonical derived caches.
- Metadata commits atomically; file candidates survive unconfirmed publication outcomes (see [storage](../STORAGE.md#commands-queries-and-idempotency)).

Document index preparation — Problem: create and reindex duplicated parser options, chunk/visual preparation, metadata construction, directory barriers and rollback, making their failure boundaries easy to drift. Decision: `store._prepare_document_publication` owns that preparation once. Create still writes one immutable source and reconciles a digest race; reindex retains the original row, source and identity, writes no source, and retires only assets named by a successful replacement. One `KnowledgePublicationAttempt` is allocated before extraction or candidate writes, then follows each returned candidate through repository publication; pre-dispatch cleanup and unknown-outcome retention stay unchanged, including witness-allocation failure. Create-only deferred OCR and both scope-sensitive enrichment schedules remain outside preparation. Alternatives: merging create/replace workflows loses their distinct races and original-source contracts; another callback/framework adds no durable authority. `test_document_index_pipeline.py` checks exact source identity, complete chunks/assets, no corpus-sized extra work and one extract/chunk/visual/index/directory/semantic publication each. This removes runtime duplication without claiming an ingestion-latency improvement.

Local publication rollback — Problem: document metadata encoding could fail after source/visual writes but before the publication handler, leaving unreferenced files. Decision: the store's publication boundary includes all preparation after visual ownership returns, plus media source rename and metadata construction. Pre-entry failure attempts every returned candidate cleanup and preserves the primary error; reindex keeps the previous source and visuals. Alternatives: guarding only the repository call misses local failures; deleting after an unknown command outcome risks committed evidence. Verify local fault matrices, cleanup interruption, and actual native restart tests; this boundary adds no worker or cache.

Candidate file ownership — Problem: redundant unlink after successful rename could prevent ownership return, and visual teardown could mask an earlier error or run twice. Decision: one writer owns the temporary through flush/fsync/rename, cleaning it only on failure; visual preparation owns extracted-spool close and rolls back returned candidates if close fails. Earlier chunk preparation closes only the still-untransferred spool. Cleanup attempts later files and records secondary control errors without replacing the primary. Alternatives: unconditional finalizers obscure which stage still owns the resource; skipping close leaks anonymous spools; immediate propagation skips remaining candidates. Verify writer/visual fault matrices and actual native restart tests. No pool, cache or persistent retention policy is added. `system_knowledge_file_ownership_20261016.json` retains cleanup failures and byte-level outcomes; streamed media source cleanup has a separate owner.

Streamed media temporary ownership — Problem: unconditional final cleanup could replace copy/metadata/unknown-commit errors even after rename consumed the temporary. Decision: `create_media_source` releases that temporary name immediately after rename and tracks its own operation failure explicitly; failed-copy cleanup preserves it, while duplicate success still removes the untransferred copy. A standalone duplicate-cleanup failure propagates, even when a caller is handling an unrelated exception. Alternatives: skipping all final cleanup leaks duplicate copies; ambient exception state can attach cleanup to the wrong caller failure; deleting the committed source after uncertain dispatch loses evidence. Verify media temporary controls and actual native restart tests; no new worker, cache or retention policy is added. `system_knowledge_media_temporary_20261016.json` retains positive duplicate controls, original-error identity and cleanup refusals.
- Derived work records source hash/version and stage provenance.
- Checkpoints are complete, idempotent semantic boundaries.
- Invalid/refused/truncated output is never cached as success.
- Binary payloads stay out of JSON transcripts and ordinary logs.
- Chat metadata is owner-resolved and model projection is request-local/bounded; client fields and request-specific base64 are never persisted authority.
- Routes parse/project; pipeline and persistence semantics live in services.
## Change routing
| Change | Start here | Verify |
|---|---|---|
| PDF extraction | `lib/pdf_parser/` | page isolation, layout policy, dependency contract |
| Paper metadata/storage | `lib/paper/library.py` + Sidecar operations | owner isolation, hash, atomic upload |
| Report/insight/QA | focused paper engine/runtime | grounding, checkpoint, abort |
| Podcast | `podcast_engine/`, runtime | script validation, audio artifact |
| Translation | `lib/translate/` or paper translator | language identity, refusal, cache |
| Chat document/video attachment | `lib/media_attachments.py` + `lib/knowledge/` | owner scope, digest reuse, bounded projection, one delete lifecycle |
| Chat video analysis | `lib/video_analysis/` | durable source-before-work, atomic evidence commit, restart/status fallback |
| Video inspection tool | `lib/video_analysis/_inspect.py` + `tool_inspect_video` | path/attachment authority, local scratch cleanup, typed errors, reused frame/transcript policy |
| Motion video | `lib/motion_video/` | plan, assets, quality gate, render settlement |

**Knowledge HTML extraction.** Problem: building general BeautifulSoup objects adds allocations and repeated traversal before document indexing. Decision: `lib/knowledge/html_text.py` owns a per-call lightweight tree and exact heading, table, entity, hidden-content and text-node projection. The ingest adapter loads it only for HTML; parser faults retain the existing text fallback. Open-tag and whitespace counters keep deep/malformed documents from quadratic stack scans. Reject regex-only stripping (loses structural recovery) and global parse caches (require extra input retention/invalidation). The immutable pre-change oracle, exact corpus checks and full-extraction measurements are in `system_knowledge_html_20261007.json`.

**Native HTML projection — Problem:** the existing optimized adapter still executes Python tokenization and tree traversal; nested empty table cells also repeat descendant walks. **Decision:** `packages/tofu-runtime/src/html_projection.rs` and `html_tokenizer.rs` provide pure Rust projection with an iterative arena, per-call ownership and a text-range index for subtrees. Generated entity, whitespace, lowercase and contextual-casing data come from the existing Python owner. `PROFILE` declares the exact observed tokenizer/owner fingerprints; other Python versions are not implicitly certified. `project_bounded` limits text assemblies plus aggregate generated heading/table text and refuses without partial publication. Source/arena storage remains input-sized; this budget does not certify aggregate RSS or replace launch-probed admission. **Alternatives:** a general HTML5 parser changes malformed recovery; using Rust's Unicode lowercase changes tag matching when its Unicode version is newer; recursive trees and repeated cell traversal retain stack/quadratic failure modes. The application adapter remains Python while real durable upload/readback, cold/memory and failure integration are completed. The explicit native binding is available through `lib/knowledge/native_html.py`, with no automatic activation. The Rust kernel and its component clocks alone do not authorize default selection. Verify `gen_native_html_projection.py --check`, native `html_projection` tests, and `benchmarks/knowledge_html/native_check.py`; retained generated data carries the PSF notice in native release archives. `system_native_html_projection_20261015.json` retains the exact differential and component timings; it is not ingestion admission.

**HTML ABI ownership — Problem:** exposing native strings as retained pointers adds release races and a second output-lifetime registry. **Decision:** the [HTML ABI](../../contracts/native_html_projection_abi_v1.json) invokes a synchronous sink exactly once with the complete result, then releases native output before return. Invalid input and projection failures invoke no sink; callback failures remain explicit. `NativeHtmlProjector` verifies the tokenizer profile, seals pinned bytes and leases loaded code through result decoding. Close rejects new calls, joins accepted calls, unloads code, then closes the descriptor. Unload failure retains ownership and refuses later work. No worker, cache or global binding is introduced. Archives declare HTML independently from Token/Flow; the same sealed library can serve all three with independent descriptor and binding ownership. **Alternatives:** two-pass sizing repeats parsing; caller-visible native output handles require another allocation registry; unjoined unload risks use-after-free. Verify the Rust ABI tests, `test_native_html_binding.py` with the actual library, and `test_native_html_archive.py` with the combined release. Kernel and binding parity do not certify application fallback, cold cost or aggregate memory. `system_native_html_abi_20261015.json` records the actual release, installed package, compiled sources and joined-close checks.

**HTML binding startup — Problem:** first-use `ctypes` loading dominates native HTML cold admission on measured hosts. **Decision:** the ABI C header declares its signatures without changing the archive contract; `gen_native_html_projection_abi.py` emits a CFFI ABI module with precomputed types. Runtime imports only the CFFI backend, and uses its explicit load/close ports after sealing. On Python builds without `os.memfd_create`, the same borrowed FFI executes the existing validated Linux syscall rather than loading a second FFI engine. Caller leases still cover sink decoding and close still joins them. CFFI is an explicit core dependency; unselected HTML remains lazy. **Alternatives:** inline CFFI parsing imports a C parser at first use; eager loading hides cost in startup; private CPython FFI internals lack a supported binding contract. Verify generated drift, actual-library parity, callback faults, unload refusal, memfd cleanup and application/storage HTTP tests. Binding-only measurements do not authorize parser defaults. The formal partial collection retains completed HTML/PDF/batch cohorts, including PDF and batch cold-tail regressions; cancellation and bounded-memory cohorts remain incomplete.

**Ingestion projection port — Problem:** binding a native parser only inside a benchmark bypasses the upload, nested-format and reindex paths. **Decision:** `ingest.extract`, `store.add_document` and `store.reindex_document` accept an explicit borrowed `html_projector`. The same callable reaches EPUB chapters, email HTML bodies and recursively parsed HTML attachments. Its owner keeps it alive through all synchronous calls and closes it after users join. Default Python parsing retains its existing fallback; explicit projector failures are propagated without fallback, including budget or closed-library refusal. Failed reindex preserves the previous durable evidence. No default activation, pool or process-global parser is added. **Alternatives:** replacing a module global conflicts with other callers; bypassing store/extract misses nested and rollback behavior. Verify `test_html_projection_port.py` plus actual sealed-library native upload/read/reindex/reopen in `knowledge_html/native_ingest_check.py`. `system_native_html_ingestion_20261015.json` retains actual source-matched storage, parser witnesses and exact traces.

**Lazy HTML — Problem:** eager loading taxes PDF owners; archive inspection repeats work for installed bytes. **Decision:** `LazyHtmlProjector` joins one explicit factory and accepted calls through close. Unused owners never load native code. Initialization failure stays failed without input-bearing tracebacks; failed unload retains ownership; self-close refuses. The verified HTML-only installer publishes bytes exclusively; acquisition still seals and checks them. Application factories accept `native_html_factory=None`; a trusted selection returns a fresh pinned binding owned by `html_application.py`'s lifespan. Knowledge upload/reindex and draft attachments borrow that application's projector, preserving owner identity and error mapping. `quart_sync.owned_sync_command` joins accepted work on disconnect before releasing request state. Shutdown fences parser calls, joins off-loop cleanup once, then reports cancellation or failure. **Alternatives:** global caches obscure ownership; eager loading taxes idle apps; fallback after explicit failure hides invalid policy. Verify service/application, actual-library HTTP and installation tests. `native_ingest_measure.py` includes first-use admission and separate memory cohorts; interruption proves post-commit recovery. Application and `system_native_html_http_storage_20261015.json` do not admit defaults. `system_native_html_lazy_ingestion_20261015.json` retains small-cohort observations and the joined cancellation-memory refusal; it grants no whole-ingestion or default-selection qualification.
## Test map
```bash
pytest -q tests/pdf_parser/test_pdf_parser_page_isolation.py tests/pdf_parser/test_pymupdf_layout_policy.py tests/paper/test_paper_ingest_persist.py tests/paper/test_paper_upload_atomic.py tests/paper/test_paper_hash_canonical.py
pytest -q tests/paper/test_paper_report_abort.py tests/paper/test_paper_checkpoints.py tests/paper/test_paper_arxiv_startup_boundary.py tests/startup/test_text_lang_startup_boundary.py
pytest -q tests/paper/test_paper_request_policy.py tests/paper/test_paper_full_tools.py tests/paper/test_paper_deepen.py tests/paper/test_paper_podcast_api.py tests/paper/test_paper_podcast_script.py
pytest -q tests/translate/test_translate_identity_invariant.py tests/translate/test_translate_refusal_cache.py tests/translate/test_translate_startup_boundary.py tests/translate/test_translate_dispatch_deadline.py tests/knowledge/test_knowledge_data_layer.py tests/knowledge/test_knowledge_enrichment_budget.py tests/knowledge/test_knowledge_pdf_resource_budget.py tests/video_analysis/test_video_analysis.py tests/frontend/test_frontend_authoritative_composer.py
pytest -q tests/motion_video/test_motion_video_engine.py tests/motion_video/test_motion_video_gate_verdict.py tests/research/test_research_workspace.py tests/research/test_research_program_v1.py tests/research/test_research_reading_browser.py
pytest -q tests/video_analysis/test_inspect_video.py tests/tools/test_inspect_video_tool_surface.py tests/motion_video/test_motion_video.py
```
**Podcast Studio — Problem/Decision/Alternatives:** estimated speech lengths cannot support faithful chapter navigation. The script and critic reuse the guarded Paper Agent lifecycle with the authoritative source and no tool grant; deterministic validators and bounded revisions remain. Optional `meta.timelineV1` follows `contracts/paper_podcast_timeline_v1.schema.json` and records actual PCM frame boundaries including injected pauses; MP3-only and inconsistent-PCM outputs withhold it. A 64-segment fixture measures 3,175 bytes of metadata. Studio owns one audio/listener/sleep-timer scope, supports measured chapter seeks and transcript highlighting, and delegates chapter questions to paper Q&A; selecting another paper releases playback without aborting durable generation. Legacy artifacts retain playback/transcripts without estimated seeks. Rejected alternatives: scaling model estimates to audio length and duplicating Agent/tool execution. Guards: `test_paper_podcast_timeline.py`, `test_frontend_paper_podcast_artifact.py`, `test_visual_paper_podcast_reader.py`. **Video Studio — Problem/Decision/Alternatives:** reading was obscured by render parameters and eagerly loaded scene players. The typed artifact reader presents one film, caption-led chapters, narration and existing paper Q&A; a scene preview opens on demand (browser fixture: one permanent video element, at most two with the preview, main film paused). Structured source beats reuse the shared Tofu Agent with verified finish/abort and no tools; Motion scene authors retain their existing Agent and quality gates. `list_motion_scenes` API metadata owns caption/program-time projections from `_timeline.py`; planned start/end never authorizes seeks. Legacy/inconsistent timing remains readable without jump controls. Media pollers consume the transport-owned Response.json() envelope projection before the shared replay gate. Late start/revision replies are fenced; explicit Stop aborts a late-created task while view detachment preserves durable work. Failed or unadopted revisions retain the current film; an applied update refreshes it while preserving playback position. Rejected alternatives: separate paper rendering/Agent pipelines and estimated chapter clocks. Guards: `test_paper_video_agent.py`, the disk-fallback scene API test, `test_frontend_paper_video_artifact.py`, and `test_visual_paper_video_reader.py`.

Research independent evaluation accepts an explicit shared `model_budget_admit` port. Primary parallel judges and disagreement tie-breaks receive the same account; typed budget refusal propagates instead of becoming degraded review data. Discovery-wide durable budget binding remains required before enabling goal limits.

The discovery review wrapper forwards an explicitly supplied budget port; review and revision layers propagate typed budget refusal rather than publishing it as ordinary degraded science. Goal-budget admission remains disabled pending complete pipeline accounting.

Discovery survey forwards an explicit shared budget through `build_survey` and every hierarchical `BoundedCalls` dispatch. Typed refusal escapes the survey abort-result projection. Existing local reservations and unknown-usage records remain conservative; this does not establish complete discovery-wide accounting or enable goal limits.

Discovery ideation forwards an explicit shared model budget to candidate generation, empty-final retries, all independent rubric judges, and revision generation. Typed generation refusal propagates before abort-result projection; existing worker failure fencing stops queued judging. Discovery-wide durable accounting remains required before admitting goal limits.

Discovery query translation forwards the explicit shared budget through translation attempts, including streaming previews and non-stream dispatch. Typed budget refusal bypasses deadline/refusal-cache and web-fallback projections; ordinary unavailable translation still permits web discovery. Complete durable discovery accounting remains required before admitting goal limits.

Budget-bound ideation search/fetch tools bind the auxiliary filter account around the joined batch and explicitly copy its request context into each worker. Swallowed filter/worker budget refusals reappear before a tool result is returned; default batch behavior and normal search errors remain. Other tool model paths and durable discovery-wide accounting still require validation.

Video analysis starts processing on demand. Its reservation token transfers cleanup ownership from the upload route to the worker; it does not reserve a capacity slot. Actual worker-start failures still clean staged input and report an error. Paper builds, subscribers and retained readers likewise have no local count admission quota; immutable receipt and owner-scoped lease checks remain.

Overleaf transfer demand — Problem: a two-request host window delayed leased independent artifact chunks. Decision: all authorized chunks start through the shared demand executor; the retired mcp_transfer_requests field is removed from the canonical/generated contract. Each validated, decoded chunk goes to one caller-owned anonymous spool at its planned offset, leaving no body in its Future. Only the caller feeds the cache receiver in artifact/offset order; all readers join before the spool closes. Lease identity, EOF/length checks, final digest, cancellation, revocation and publication remain. Alternatives: larger windows retain waiting; retaining all completed response strings inflates RAM; concurrent cache appends lose order. Measurement: a controlled 32-read / 2,097,152-byte fixture completed in 165.15 ms with idle hint 1, zero surviving threads and zero spool descriptors; transient spool data is bounded by the admitted receipt byte set, and its lifetime ends after joined cleanup.

Overleaf export ownership — Problem: the MCP exporter refused independent builds behind one global compiler slot, eight records and worst-case aggregate byte reservations. Decision: independent identities start immediately and retain immutable anonymous-file leases until release/expiry; duplicates share one completion and never compile twice. A cancelled duplicate waiter cannot cancel its producer. Aggregate record/cache admission fields are retired from the canonical/generated contract; the legacy constructor cache hint grants no refusal. Individual artifact/build framing bounds and real file failures remain explicit. Shutdown cancels and joins producers before closing borrowed streams. Alternatives: larger slots preserve refusal; evicting live leases breaks transferred identity; duplicate compilation loses same-request evidence. Controlled 32-export rendezvous, duplicate cancellation, physical disk failure and lease-retirement tests verify the boundary. Measurement: 32 controlled exports reach the compiler concurrently, retain all 32 readable leases and retire 64 anonymous artifact descriptors on joined close.

VLM batch demand — Problem: synchronous PDF transcription retained a thread count ceiling after the task registry moved to demand ownership. Decision: every eligible page batch starts through the shared executor; worker parameters and launch policy are idle reuse hints. A genuinely unstarted batch receives its ordinary positioned error/progress outcome while published siblings remain owned. Batch grouping, model assignment, explicit aborts, output ordering and finite 429 attempts retain their contracts. Alternatives: larger fixed pools still queue; dropped batches lose page evidence; detached model calls lose cleanup. Rendezvous and real worker-start failure tests verify this boundary. Measurement: a controlled 32-batch rendezvous with idle hint 1 completed in 12.24 ms; output order, one progress outcome per batch and zero surviving threads were verified.

VLM page ownership — Problem: launch-memory page admission rejected complete PDFs and eager lists retained every JPEG. Decision: retire TOFU_PDF_VLM_MAX_PAGES from the resource contract and launch projection; preserve only explicit caller page budgets. Rendered JPEGs go to one caller-owned anonymous file with resident offset metadata; independent model batches read their slices only while calling. Executor exit joins all readers before file close, including aborts and callback failures; render/write failures close both document and spool and propagate their real cause. VLM rendering uses one owned native child per document; in-process callers retain their MuPDF safety lock. Alternatives: raising page caps preserves refusal; eager all-page lists scale RAM with the document; closing before join invalidates borrowed inputs. The spool grows only with rendered document bytes and is reclaimed on return/error, with no persistent cache or admission byte quota. Measurement: a controlled 2,051-page / 2,100,224-byte fixture completed in 26.96 ms with eight concurrent batches and idle hint 1, preserved all ordered pages and retired its one spool descriptor.

VLM render process ownership — Problem: a global MuPDF lock serialized independent VLM documents even after demand dispatch. Decision: each VLM render starts a standalone child immediately, writes length-framed JPEGs straight to the caller-owned anonymous spool, and returns a checked completion. The shared render kernel owns document close and explicit page budgets in both process and in-process entry points; the child never imports application bootstrap or receives account credentials. Cancellation and callback failures terminate, escalate to kill if needed, and join the child before closing source/output descriptors. Signal failure retains ownership until exit; launch/native/framing failures never publish partial pages or retry ambiguously. Alternatives: removing the lock inside one process risks unsafe MuPDF concurrency; larger process windows preserve waiting; pipe/result image lists duplicate document-wide RAM. Child concurrency follows active demand, with no resident idle render pool. Temporary growth is source bytes plus JPEG/frame bytes per active document and ends on joined completion. Measurement: 16 real controlled children rendezvoused and rendered 524,288 JPEG bytes in 408.90 ms; every child and source/spool descriptor retired. Native PDF smoke testing runs when the host-installed MuPDF library is compatible.

Knowledge OCR process ownership — Problem: PyMuPDF's OCR call (`fz_write_pixmap_as_pdfocr`) holds the GIL for its whole Tesseract pass. A 2026-11-01 `py-spy --gil` capture caught five event-loop stalls of 1.5–11.8 s in which an MCP-screenshot OCR thread was the only GIL holder; 19 OCR passes froze the whole server for about 96 of 1,200 seconds, and clients saw 20–27 s "slow storage" outliers. Decision: image and scanned-PDF OCR run in one child per job, started from the pinned `lib/knowledge/_ocr_worker.py` through the shared owned-helper launcher (`lib/runtime/owned_helper_process.py`) that the VLM renderer uses; the calling thread only waits. The child receives loader/temp/locale paths plus `TESSDATA_PREFIX`, never credentials. The kernel is the former in-process code, so text, warnings, explicit page ranges and text budgets are unchanged. Per-language failures return as aggregated debug diagnostics; a child error, crash or invalid completion raises `OcrWorkerError`, and the knowledge callers stay best-effort (empty image OCR text; the scanned-PDF "OCR was unavailable" warning). A native crash now ends one child instead of the server. The child owns a private MuPDF context on one thread, so OCR no longer takes `PYMUPDF_LOCK` or blocks in-process MuPDF work. Children start per job with no pool, slot, count or timeout; temporary growth is the source and completion files plus one interpreter (about 0.25–0.7 s to start and import PyMuPDF, off the GIL) per running job. Alternatives: a thread offload still holds the GIL; the classic PDF spawn pool imports application modules from the live checkout (excluded from pinned helpers) and would impose its parse timeout and idle policy on OCR; a warm OCR pool needs idle-sizing knobs. Measurement (`test_knowledge_ocr_process.py`): a 1.1 s OCR stalled a 1 ms main-thread ticker for 1.03–1.09 s in-process and 0.002 s through the child, with identical text. Burst (`benchmarks/ocr_gil_ticks.py`: five 4-line screenshots on concurrent task threads beside two CPU-bound threads, three alternating fresh-process pairs against the pre-change export): the longest main-thread tick gap fell from 2.68–2.81 s to 37–117 ms, gaps over 1 s from 5 to 0, summed gaps over 50 ms from 13.3–13.7 s to 0–0.33 s, and burst wall time from 15.8–16.4 s to 3.7–4.6 s, with identical OCR digests.

Knowledge OCR language fallback — Problem: OCR re-ran the full Tesseract pass with `eng` whenever `chi_sim+eng` returned no text, doubling the cost of every blank screenshot or page. The rule arrived without rationale in the 2026-10-22 history rebuild (91b4c7e20); no test, changelog or journal entry records a recall need. Decision: `chi_sim+eng` runs once per image or page; `eng` runs only when that pass cannot run (it raises, for example when Tesseract refuses the combined language data). Empty text is a result. Alternatives: keeping the empty-text retry bought no measured recall; removing the retry entirely would turn a refused combined language set into no OCR. Evidence: of the owner's 200 most recent stored screenshots, `chi_sim+eng` returned text for 199 and the remaining one stayed empty under `eng`; with PyMuPDF 1.27.2.3 a set with one missing language (`nosuchlang+eng`) returned exactly the `eng` text, while a set with no loadable language raised "Tesseract language initialisation failed". Verify `test_eng_retry_runs_only_when_the_primary_pass_cannot_run`.

Tool-result image OCR after the receipt — Problem: MCP and browser screenshots were indexed inside the tool round (`_prepare_screenshot_replay` → `capture_mcp_result_images` → `ingest_mcp_image` → `add_document`), so each one added a 1–25 s Tesseract pass to the tool result's critical path while holding the task's media lock, although the receipt and replay need only the durable original. Decision: `ingest_mcp_image` passes `defer_image_ocr=True`; `add_document` commits the original, asset row and visual proxy chunk before the receipt, and the owned `lib/knowledge/image_ocr_jobs.py` job then publishes `ocr_text` with the rebuilt proxy chunk through `knowledge.asset.update` (the visual-enrichment command), producing the same chunk content and search terms as synchronous indexing. Jobs start per new asset with no count limit and coalesce per owner and asset; the task-worker shutdown stops them: running jobs are cancelled, their OCR children terminated and joined, nothing is written afterwards, every carrier is joined and the owner reopens. The deferred document's `method` stays `image-local`. Uploads and reindex keep synchronous OCR because attachment projections read the proxy text. Cache: the owner's content-addressed record is the exact OCR cache; identical bytes return the existing document (`document_by_digest`) and never reach OCR again, also while its job runs. Deleting the document removes the entry and `reindex_document` is the explicit recompute. A process exit loses only in-flight derived text; that record keeps empty OCR text, as after an OCR failure, until reindexed. Alternatives: a process-wide sha256-to-text map crosses owners and needs a retention bound for hits the record already serves; deferring persistence would break the receipt contract; a durable OCR status needs a new asset field in both storage engines for a reconstructible proxy that search ignores until the attachment is promoted. Measurement (five 4-line screenshots through `ingest_mcp_image` on a disposable SQLite sidecar, two alternating pairs): after the first call, each receipt took 3.2–5.0 s before and 0.45–2.3 s after, against a 0.48–1.0 s persistence floor measured with OCR stubbed; identical OCR text was indexed 10.8–15.5 s after the burst started instead of inline. Verify `test_knowledge_attachment_ocr.py`.

OCR publication authority holds — Problem: on 2026-11-13 five deferred-OCR `knowledge.asset.update` commands (3.3–5.5K OCR characters) held the native authority for 5–23 s, one past the 10 s wedge threshold. Each writes one term posting per distinct OCR term, so a CJK-heavy page exceeds the about 1,500 postings the overlay envelope carries; the commit then takes the tree-synchronous path, which drains every pending overlay write and reads cold pages under the writer. Updates of the same size held under 1 s when the overlay was small, and other commands produced 86 of the 91 holds of 1 s or more that night. Decision: no knowledge-side change. The engine's general tree-path work (no full overlay drain or FUSE I/O inside a foreground hold) covers these updates with every other oversized commit. Alternatives: a cursor-driven multi-command posting rebuild would add a second, knowledge-only mechanism beside that engine fix; diffing old against new postings saves under 1% of an OCR publication's writes, because the pre-OCR proxy shares only about ten terms with the new one and a delete followed by a put of the same key already collapses into one write. The diff would only help re-updates such as visual enrichment after OCR, which is off by default and never runs on attachment-scope images. Slow-hold lines now name the path and why it was taken (`docs/RESOURCE_CONTROL.md`, "Commit shape on the hold line").

Knowledge asset ownership — Problem: asset-count and aggregate-byte limits silently omitted visuals and the old result list retained all originals in RAM. Decision: anonymous-file sequences retain ordered raw bytes and metadata; only offsets remain resident, and the store reads one visual at a time. Count/total byte and Knowledge page knobs are retired; per-image validation keeps its owner. Metadata updates preserve original raw offsets, including OCR and nested-email caption adaptation. Explicit store close runs on success and rollback; spool I/O failure aborts extraction rather than becoming a skipped image or successful partial import. Alternatives: larger quotas still omit evidence; unlimited lists retain corpus-sized memory; repeating extraction changes the observed source. Verify `test_asset_spool_demand.py`: 2,049 assets exceeding old count/byte knobs remain available, input objects release immediately, metadata updates preserve raw bytes, and later durable-write failure closes the spool and rolls back files.

Controlled extraction measurement: 2,049 synthetic visuals retained 2,106,372 raw bytes in 465 ms, with 1,956,084 peak tracemalloc bytes including ZIP metadata and spool offsets. Originals are not retained by the result; each store read loads one visual. This measures extraction ownership, not image decoding or durable backend throughput. PDF tests also retain all 401 visual candidates on one page beyond the old asset-count quota.

Classic PDF page ownership — Problem: a launch-derived page estimate and a 4,096-page hard cap silently narrowed caller ranges and omitted late evidence. Decision: zero means actual document length, and positive max_pages selects the caller range without a resource clamp. Rich/raw text traversal, image traversal and processed/truncated metadata resolve the same effective range. Structured conversion uses its whole-document path only when compatible with the explicit caller range. Output/image projections, deadlines, native safety locking and joined process ownership retain their separate contracts. The legacy launch page estimate is a legacy launch hint; it grants no traversal or waiting quota. Alternatives: larger caps still omit evidence; removing output budgets changes context/transport authority; dropping native safety locking is unproven. Verify `test_classic_page_demand.py`: 5,001 pages survive despite old knob 1, explicit range 2 remains 2, and a requested 10,000 is not silently reduced to 4,096.
PDF image codec demand — Problem: importing figure detection loaded Pillow even when a document contained no visuals. Decision: resize and continuation stitching import their optional codec at actual image use; text-only extraction and image-facade discovery avoid it. Missing-codec resize keeps the original-byte fallback; missing-codec stitching returns its existing no-stitch result, while control exceptions propagate. Alternatives: eager preloading moves the cost to startup; skipping figure discovery loses evidence; a global lazy proxy adds an unnecessary owner. Verify fresh-process no-image extraction, real resizing, captioned figures and continuation stitching. No pool or cache is added. The paired cold pilot and diagnostic receipts retain all samples and do not certify defaults or whole-domain performance.

## Video inspection tool (`inspect_video`)

**Problem:** the agent could obtain videos it could not watch. `browser_download_url_to_server` stages page videos under `data/fetched/server-download-*`, projects contain recordings, and chat uploads are only `att_media_<id>` references; frame and transcript extraction ran only inside the upload route.

**Decision:** `inspect_video` is the read-only sibling of `inspect_image`: the same project handler, executor table, path rules (project-relative, absolute behind the remote-caller `enforce_abs_read` guard, `att_media_` video references resolved under the owner) and image-batch presentation. `lib/video_analysis/_inspect.py::inspect_video_file` copies the source into a process-owned `job_*` directory under `scratch_root()` (never decoded on the FUSE mount, removed in `finally`), probes the copy with motion_video's `probe_video`, optionally cuts a frame-accurate `start`/`end` segment with the same ffmpeg owner (an ffmpeg-native mpeg4/pcm intermediate scaled by the extraction filter), and then reuses `extract_frames` (`frame_target_for_duration` uniform cadence plus scene cuts, JPEG at most `FRAME_LONG_SIDE_PX`) and `transcribe_track`. When the active model is known, frames are thinned by the send-time policy uploaded videos already use (`video_frame_budget` + `_thin_frames`); a model without vision receives the text view and no frame work. The result is the read_files `__batch_images__` shape, so every frame reaches the vision model, the UI renders the tiles, and replay/compaction treat it like other image batches; `_no_vision_fallback` keeps the text for a text-only model. The text lists probe facts (duration, resolution, fps, video and audio codecs), each frame's timestamp in image order, and the transcript as one segment stamped with the covered window (the STT chain returns untimed text; a narrower window gives finer alignment) or an explicit `Transcript: unavailable (<reason>)`. Failures are typed tool errors with next actions: `video_analysis_disabled`, `video_path_required`/`video_path_invalid`/`video_path_denied`, `video_attachment_unresolved`, `video_file_not_found`, `video_ffmpeg_unavailable`, `video_not_a_video`, `video_unreadable`, `video_read_failed` and `video_invalid_window`. The tool is idempotent but never same-task cached (a staged path can change outside the task's write fence), is eager and always routed like `inspect_image` because `read_files`' video/audio refusal, fetch_url's staged video/audio note and the page-media inventory footer point to it (its ranking-only hints still serve local Tool Search), and adds no setting or knob. Both `read_files` paths share the project reader's binary rule (a NUL byte, or more than 30% control bytes, in the first 8 KiB); compressed video and archives reach only the NUL test, and a file whose extension or sniffed container (`sniff_video_container`, moved from the upload route to its owner) marks a video names `inspect_video` instead of decoding its bytes as text. Its ffmpeg passes keep the extraction owner's deadlines and, like the upload pipeline, are not interrupted by Stop. `probe_video` now falls back to the container duration (Matroska/WebM declare none per stream, which also failed their uploads) and reports the audio codec. `frame_target_for_duration` takes the probed frame rate and never exceeds the frames that exist in the span, so short windows and clips are not padded with duplicate frames (uploads pass the same bound). `transcribe_track` keeps its never-raises contract when the transcription-availability check itself fails (a model-routing store outage becomes `unavailable` with a reason), so frames and probe facts survive and an upload is not failed by its optional transcript.

**Alternatives considered:** reusing the asynchronous upload route would persist an attachment, storyboard and Knowledge evidence for every look, require an upload session plus polling, and duplicate stored originals. Sending raw video to providers works only for a few video-capable models and bypasses the frame budget, compaction and replay lanes. A browser-specific tool would cover only page videos, while the staged-file path already unifies browser, project and chat sources.

**Audio-only input — Problem:** the page-media inventory lists `<audio>`, `browser_download_url_to_server` and `fetch_url` stage audio files, but no tool read a staged audio-only file: `inspect_video` refused it as not a video and the inventory footer said so.

**Decision:** `inspect_video` takes an audio-only file (mp3, m4a, aac, wav, ogg/opus, flac, webm audio) as a first-class input under its existing name and schema. `probe_video(..., allow_audio_only=True)` answers from the same single ffprobe or `ffmpeg -i` call with an empty video codec, the audio codec and duration; sample rate and channels are not probe facts, and every other caller still gets `None` for a file without a video stream. An attached cover picture (ID3 APIC, MP4 `covr`) is not a video stream on either probe path: `ffmpeg -i` lists it without a frame rate, and ffprobe reports it through `stream_disposition=attached_pic` in the same query. Without that, a podcast with cover art probed as a video and extracted no frames. The result is the text-only shape: probe facts (`video no · audio yes (<codec>)`), the window line, `Frames: none (audio-only file: no video stream).`, and the transcript from the unchanged `transcribe_track` with the same ok/unavailable/failed wording. `start`/`end` cut a PCM segment of the first audio stream with the same ffmpeg owner and clamp like video. A file with a video stream behaves as before. `_config.py` stays the single source of media-type facts: `AUDIO_EXTS` sits beside `VIDEO_EXTS`, and `sniff_audio_container` beside `sniff_video_container`. It recognizes an ID3 tag or MPEG/ADTS frame sync (except `FF FE`, the UTF-16LE byte-order mark), RIFF/WAVE, OggS and fLaC. ISO-BMFF stays `mp4` in the video sniff, which may be audio or video. The upload route still accepts only `VIDEO_EXTS` and sniffed video containers. `read_files`' binary refusal on both read paths, fetch_url's staged `audio/*` note and the page-media footer name `inspect_video` for audio. A non-media file keeps `video_not_a_video` ("not a video or audio file"), and an undecodable file named as audio is `video_unreadable`.

**Alternatives considered:** a separate `inspect_audio` tool was rejected: it adds another eager schema to every request and a second pointer to keep routed. Renaming `inspect_video` was rejected: it would churn the public tool contract and the recorded replay fixtures. Known gaps: the UI inventory copy still describes video only, and sentence-form Chinese audio queries do not rank in local Tool Search without a shared `audio` capability concept. Keyword queries such as `音频 转写` do rank.

## Video source demand

Source upload, image/video evidence, office/archive extraction and native PDF reader rules are detailed in [Media source admission](../MEDIA_SOURCE_ADMISSION.md). They apply the shared [resource contract](../RESOURCE_CONTROL.md), preserve caller selections and retain source/hash, authorization, cancellation and cleanup boundaries.

<!-- Evidence note: former docs/evidence/ artifact snapshots cited here were retired from the tree; cited JSON artifacts remain recoverable from git history. -->
