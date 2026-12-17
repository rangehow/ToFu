// @ts-check
/* Generated lazy retained runtime: upload. Do not edit directly. */
import { featureRegistry as runtimeScope } from '../feature-registry';
import { t } from '../i18n/index';
import { escapeHtml } from '../html-safety';
import { showAttachmentPreview, closeAttachmentPreview } from '../attachment-preview-lifecycle';

const Api = runtimeScope.Api;
if (!Api || typeof Api !== 'object') throw new Error('upload runtime dependency is unavailable: Api');
const Icon = runtimeScope.Icon;
if (typeof Icon !== 'function') throw new Error('upload runtime dependency is unavailable: Icon');
const apiUrl = runtimeScope.apiUrl;
if (typeof apiUrl !== 'function') throw new Error('upload runtime dependency is unavailable: apiUrl');
const config = runtimeScope.config;
if (!config || typeof config !== 'object') throw new Error('upload runtime dependency is unavailable: config');
const debugLog = runtimeScope.debugLog;
if (typeof debugLog !== 'function') throw new Error('upload runtime dependency is unavailable: debugLog');
const showToast = runtimeScope.showToast;
if (typeof showToast !== 'function') throw new Error('upload runtime dependency is unavailable: showToast');
const showConfirm = runtimeScope.showConfirm;
if (typeof showConfirm !== 'function') throw new Error('upload runtime dependency is unavailable: showConfirm');
const updateSendButton = runtimeScope.updateSendButton;
if (typeof updateSendButton !== 'function') throw new Error('upload runtime dependency is unavailable: updateSendButton');
const errorEnvelopeMessage = runtimeScope.errorEnvelopeMessage;
if (typeof errorEnvelopeMessage !== 'function') throw new Error('upload runtime dependency is unavailable: errorEnvelopeMessage');
const pendingImages = runtimeScope.pendingImages;
if (!pendingImages || typeof pendingImages !== 'object') throw new Error('upload runtime dependency is unavailable: pendingImages');
const projectState = runtimeScope.projectState;
if (!projectState || typeof projectState !== 'object') throw new Error('upload runtime dependency is unavailable: projectState');
const getActiveConv = runtimeScope.getActiveConv;
if (typeof getActiveConv !== 'function') throw new Error('upload runtime dependency is unavailable: getActiveConv');
const _applyProjectData = runtimeScope._applyProjectData;
if (typeof _applyProjectData !== 'function') throw new Error('upload runtime dependency is unavailable: _applyProjectData');
const onProjectAttached = runtimeScope.onProjectAttached;
if (typeof onProjectAttached !== 'function') throw new Error('upload runtime dependency is unavailable: onProjectAttached');
/* ===== migrated source: upload.js ===== */
/* ═══════════════════════════════════════════
   upload.js — File Upload, Preview & VLM
   ═══════════════════════════════════════════ */
var pendingPdfTexts = (typeof runtimeScope !== 'undefined' && Array.isArray(runtimeScope.pendingPdfTexts))
  ? runtimeScope.pendingPdfTexts : [];  // shared live array with app-runtime / main.js
var pendingVideos = (typeof runtimeScope !== 'undefined' && Array.isArray(runtimeScope.pendingVideos))
  ? runtimeScope.pendingVideos : [];    // shared live array with app-runtime / main.js
var pdfProcessing = 0;

// ── VLM sessionStorage persistence ──
// Key: 'tofu_vlm_pending' → JSON array of {name, text, pages, textLength,
// isScanned, method, vlmStatus, vlmTaskId, vlmProgress, vlmError}
// Migrate from legacy 'chatui_vlm_pending' once on load so users mid-VLM-batch
// don't lose their pending state when they refresh after the rename rollout.
var _VLM_STORAGE_KEY = 'tofu_vlm_pending';
(function _migrateLegacyVlmKey() {
  try {
    const _legacy = sessionStorage.getItem('chatui_vlm_pending');
    if (_legacy && sessionStorage.getItem(_VLM_STORAGE_KEY) == null) {
      sessionStorage.setItem(_VLM_STORAGE_KEY, _legacy);
      sessionStorage.removeItem('chatui_vlm_pending');
    }
  } catch (_e) { /* sessionStorage may be disabled — no-op */ }
})();

/** Save current pendingPdfTexts + VLM task state to sessionStorage. */
function _vlmSaveState() {
  try {
    // An in-flight upload cannot resume after reload (its File is gone), and an
    // archive chip is only a label for an already-mounted project root.
    var items = pendingPdfTexts.filter(function(p) {
      return p && p.method !== 'parsing' && !p._archive;
    }).map(function(p) {
      return {
        name: p.name, text: p.text, pages: p.pages,
        textLength: p.textLength, isScanned: p.isScanned,
        method: p.method, vlmStatus: p.vlmStatus || '',
        vlmTaskId: p._vlmTaskId || '', vlmProgress: p.vlmProgress || '',
        vlmError: p.vlmError || '',
        _docIcon: p._docIcon || '',
        attachmentId: p.attachmentId || '', kind: p.kind || '',
        status: p.status || '', mimeType: p.mimeType || '',
        sizeBytes: p.sizeBytes || 0, sourceUrl: p.sourceUrl || '',
        previewUrl: p.previewUrl || '', textChars: p.textChars || 0,
      };
    });
    if (items.length > 0) {
      sessionStorage.setItem(_VLM_STORAGE_KEY, JSON.stringify(items));
    } else {
      sessionStorage.removeItem(_VLM_STORAGE_KEY);
    }
  } catch (e) { /* quota exceeded — ignore */ }
}

/** Clear VLM persistence from sessionStorage. */
function _vlmClearState() {
  try { sessionStorage.removeItem(_VLM_STORAGE_KEY); } catch (e) { /* ignore */ }
}

/**
 * Restore pendingPdfTexts from sessionStorage after page refresh.
 * For entries that were VLM-parsing, attempt to reconnect to the server task.
 * Call this once on page load (before initActiveTasks).
 */
async function _vlmRestoreState() {
  var raw;
  try { raw = sessionStorage.getItem(_VLM_STORAGE_KEY); } catch (e) { return; }
  if (!raw) return;
  _vlmClearState();  // consume once — will re-save as polling progresses
  var items;
  try { items = JSON.parse(raw); } catch (e) { return; }
  if (!Array.isArray(items) || items.length === 0) return;

  console.log('%c[VLM-Restore] Recovering %d PDF(s) from sessionStorage', 'color:#f59e0b;font-weight:bold', items.length);

  for (var i = 0; i < items.length; i++) {
    var saved = items[i];
    var pdfObj = {
      name: saved.name, text: saved.text || '', pages: saved.pages || 0,
      textLength: saved.textLength || 0, isScanned: !!saved.isScanned,
      method: saved.method || 'text',
      vlmStatus: saved.vlmStatus || '', vlmProgress: saved.vlmProgress || '',
      vlmError: saved.vlmError || '',
      _vlmAlive: true, _docIcon: saved._docIcon || '',
      attachmentId: saved.attachmentId || '', kind: saved.kind || '',
      status: saved.status || '', mimeType: saved.mimeType || '',
      sizeBytes: saved.sizeBytes || 0, sourceUrl: saved.sourceUrl || '',
      previewUrl: saved.previewUrl || '', textChars: saved.textChars || 0,
    };
    pendingPdfTexts.push(pdfObj);

    // If VLM was in progress, try to reconnect
    if (saved.vlmStatus === 'parsing' && saved.vlmTaskId) {
      pdfObj._vlmTaskId = saved.vlmTaskId;
      pdfObj.vlmStatus = 'parsing';
      // Resume polling in background
      _vlmResumePoll(pdfObj, saved.vlmTaskId);
    } else if (saved.vlmStatus === 'parsing' && saved.name) {
      // No taskId saved — try to find by filename on server
      _vlmReconnectByFilename(pdfObj, saved.name);
    }
    // For done/failed/timeout/unavailable entries, just restore as-is
  }
  renderImagePreviews();
}

/** Resume VLM polling for a known taskId (after refresh). */
function _vlmResumePoll(entry, taskId) {
  console.log('[VLM-Restore] Resuming poll for task %s (%s)', taskId, entry.name);
  var onUpdate = function() { renderImagePreviews(); _vlmSaveState(); };
  var isAlive = function() { return entry._vlmAlive !== false; };
  // Run the polling part of _vlmParseEntry (no need to re-upload the file)
  _vlmPollTask(entry, taskId, isAlive, onUpdate);
}

/** Try to reconnect to a VLM task by filename when taskId was lost. */
async function _vlmReconnectByFilename(entry, filename) {
  try {
    var data = await Api.pdf.vlmTasks(filename);
    if (!data) {
      console.warn('[VLM-Restore] Task lookup failed for %s', filename);
      entry.vlmStatus = 'unavailable';
      renderImagePreviews();
      return;
    }
    if (!data.tasks || data.tasks.length === 0) {
      console.warn('[VLM-Restore] No active VLM task found for %s', filename);
      // Task may have completed and expired — keep text parse result
      if (entry.text) {
        entry.vlmStatus = '';  // clear stale parsing status
      } else {
        entry.vlmStatus = 'unavailable';
      }
      renderImagePreviews();
      return;
    }
    // Use the most recent task
    var task = data.tasks[0];
    console.log('[VLM-Restore] Found task %s for %s (status=%s)', task.taskId, filename, task.status);
    entry._vlmTaskId = task.taskId;
    if (task.status === 'processing') {
      entry.vlmStatus = 'parsing';
      entry.vlmProgress = task.progress;
      var onUpdate = function() { renderImagePreviews(); _vlmSaveState(); };
      var isAlive = function() { return entry._vlmAlive !== false; };
      _vlmPollTask(entry, task.taskId, isAlive, onUpdate);
    } else if (task.status === 'done') {
      // Fetch full result
      var taskData = await Api.pdf.vlmPoll(task.taskId);
      if (taskData && taskData.result) {
        entry.text = taskData.result;
        entry.textLength = taskData.textLength || taskData.result.length;
        entry.method = 'vlm';
        entry.vlmStatus = 'done';
      }
    } else if (task.status === 'error') {
      entry.vlmStatus = 'failed';
      entry.vlmError = errorEnvelopeMessage(task.error);
    }
    renderImagePreviews();
    _vlmSaveState();
  } catch (e) {
    console.warn('[VLM-Restore] Reconnect failed for %s:', filename, e);
    entry.vlmStatus = 'unavailable';
    renderImagePreviews();
  }
}



// ── Image/PDF upload ──
async function uploadImageToServer(imgObj) {
  try {
    const data = await Api.images.upload({ base64: imgObj.base64, mediaType: imgObj.mediaType });
    if (data && data.url) {
      // Store the CANONICAL server-relative URL ('/api/images/<f>'), NOT
      // apiUrl(data.url) — apiUrl() bakes in BASE_PATH (under a reverse proxy
      // that is '/proxy/<port>'), which was persisted into the DB and later
      // broke inspect_image's ref resolution (it expected a bare /api/images/
      // path). Prefixing for display/fetch is done at the consumer via
      // apiUrl(); the stored value stays environment-independent (§3.5).
      imgObj.url = data.url;
    }
  } catch (e) {
    debugLog("Image upload failed: " + e.message, "warn");
  }
}

async function _ensureOwnedImageAttachment(image, signal) {
  if (!image.attachmentId) {
    const extension = {
      'image/png': 'png', 'image/jpeg': 'jpg', 'image/webp': 'webp', 'image/gif': 'gif',
    }[image.mediaType];
    if (!extension || !image.base64) throw new Error('Image attachment bytes are unavailable');
    const bytes = Uint8Array.from(atob(image.base64), (character) => character.charCodeAt(0));
    const form = new FormData();
    form.append('file', new Blob([bytes], { type: image.mediaType }), `image.${extension}`);
    const response = await Api.media.upload(form, { signal });
    if (response?.attachment?.kind !== 'image' || !response.attachment.attachmentId) {
      throw new Error('Image attachment upload failed');
    }
    image.attachmentId = response.attachment.attachmentId;
  }
  return { kind: 'image', attachmentId: image.attachmentId };
}

function _composerImageStillPending(image) {
  return pendingImages.some((pending) =>
    (image.attachmentId && pending?.attachmentId === image.attachmentId)
    || (image.base64 && pending?.mediaType === image.mediaType && pending.base64 === image.base64));
}
/**
 * Client-side image pre-shrink. Downscales only when the image exceeds the
 * long-side cap (MAX_UPLOAD_LONG_SIDE_PX in packages/tofu-front-rs/host/src/routes, delivered via
 * /api/server-config as runtimeScope._uploadShrinkPolicy). An image already
 * within the cap is sent as its exact source bytes: a canvas re-encode at the
 * same dimensions would add a lossy generation (and PNG screenshots would be
 * flattened) without changing anything the server needs. The server applies
 * the same boundary, so an image downscaled here is not encoded again on
 * arrival.
 *
 * @param {File}   file
 * @param {number} userMaxWidth  Optional user override from Settings.
 *                               `0` / falsy  → follow server policy.
 *                               `>0`         → TIGHTEN only (min with server cap).
 */
function compressImage(file, userMaxWidth) {
  // ── Resolve policy from server, with safe fallbacks that match the backend
  //    defaults in packages/tofu-front-rs/host/src/routes. If the /api/server-config request hasn't
  //    returned yet, these fallbacks keep us consistent instead of guessing. ──
  const policy = (typeof window !== 'undefined' && runtimeScope._uploadShrinkPolicy) || {};
  const SRV_MAX_PX    = policy.max_long_side_px  || 2048;   // MAX_UPLOAD_LONG_SIDE_PX
  const SRV_QUALITY   = (policy.jpeg_quality     || 90) / 100;

  // User override can only TIGHTEN the cap (smaller = stricter). A 0/negative
  // value means "trust the server policy" — the new default.
  const effectiveMaxPx = (userMaxWidth && userMaxWidth > 0)
    ? Math.min(userMaxWidth, SRV_MAX_PX)
    : SRV_MAX_PX;

  return new Promise((resolve) => {
    const reader = new FileReader();
    reader.onload = (ev) => {
      const dataUrl = String(ev.target.result || "");
      const originalBytes = Math.round((dataUrl.length * 3) / 4);
      const passthrough = () => resolve({
        base64: dataUrl.split(",")[1],
        mediaType: file.type,
        preview: dataUrl,
        sizeKB: Math.round(originalBytes / 1024),
      });

      // ── Load image to inspect dimensions ──
      const img = new Image();
      img.onload = () => {
        const { width: origW, height: origH } = img;
        const longSide = Math.max(origW, origH);

        // No downscale needed → send the exact bytes we read. The backend
        // keeps them unchanged for the same reason (same long-side boundary),
        // so the file never takes an unnecessary lossy generation.
        if (longSide <= effectiveMaxPx) {
          passthrough();
          return;
        }

        const scale = effectiveMaxPx / longSide;
        const w = Math.max(1, Math.round(origW * scale));
        const h = Math.max(1, Math.round(origH * scale));
        const canvas = document.createElement("canvas");
        canvas.width = w;
        canvas.height = h;
        canvas.getContext("2d").drawImage(img, 0, 0, w, h);
        // PNG stays PNG (lossless); other formats take one JPEG generation.
        const t = file.type === "image/png" ? "image/png" : "image/jpeg";
        const d = canvas.toDataURL(t, SRV_QUALITY);
        resolve({
          base64: d.split(",")[1],
          mediaType: t,
          preview: d,
          sizeKB: Math.round(Math.round((d.length * 3) / 4) / 1024),
        });
      };
      img.onerror = () => {
        // Couldn't decode in browser — just send original, server will re-check.
        passthrough();
      };
      img.src = dataUrl;
    };
    reader.readAsDataURL(file);
  });
}
// ── Shared core: process an image file (compress + upload) ──
// Returns a fully-formed imgObj with base64, mediaType, preview, sizeKB, url.
// Used by: handleFileUpload, paste handler, drag-drop, edit mode.
async function processImageFile(file) {
  // imageMaxWidth is now an OPTIONAL user override that can only TIGHTEN
  // the server's policy (lower = stricter). 0 / unset = follow server.
  // Legacy default of 1024 was the bug behind the "uploaded image is blurry"
  // complaint — we no longer hardcode any cap on the client.
  const d = await compressImage(file, config.imageMaxWidth || 0);
  await uploadImageToServer(d);
  return d;
}

// ── Shared core: persist + index a PDF through the unified attachment API ──
// The composer keeps only canonical display metadata; parsed text and page
// images remain server-side and are projected into a model request on demand.
// Used by: handlePDFUpload, drag-drop, edit mode.
async function parsePdfToServer(file, pdfObj, opts) {
  const { onUpdate } = opts || {};
  const formData = new FormData();
  formData.append("file", file);
  const data = await Api.media.upload(formData);
  const attachment = data && data.attachment;
  if (!attachment || !attachment.attachmentId)
    throw new Error((data && data.error) || "Attachment indexing failed");
  Object.assign(pdfObj, attachment, {
    text: "",
    pages: attachment.pages || 0,
    textLength: attachment.textChars || 0,
    isScanned: false,
    method: attachment.method || "indexed",
  });
  if (onUpdate) onUpdate();
  _vlmSaveState();  // Persist text parse result so it survives refresh
  return { data: {
    textLength: pdfObj.textLength, totalPages: pdfObj.pages,
    isScanned: false, method: pdfObj.method, warnings: [],
  } };
}

// ── Document extensions recognized for server-side parsing ──
var _DOC_EXTS = new Set([
  '.docx', '.doc', '.pptx', '.ppt', '.xlsx', '.xls',
  '.txt', '.md', '.markdown', '.csv', '.tsv',
  '.json', '.jsonl', '.xml', '.html', '.htm',
  '.log', '.yaml', '.yml', '.toml', '.ini', '.cfg',
  '.rst', '.tex', '.bib', '.srt', '.vtt',
  '.py', '.js', '.ts', '.java', '.c', '.cpp', '.h', '.hpp',
  '.go', '.rs', '.rb', '.php', '.sh', '.bash', '.zsh',
  '.css', '.scss', '.less', '.sql', '.r', '.m', '.swift',
]);
function _getFileExt(name) {
  const i = name.lastIndexOf('.');
  return i >= 0 ? name.slice(i).toLowerCase() : '';
}

// Document MIME types (mirrors the `application/*` half of #fileInput's accept).
// Needed because Android content:// URIs handed to <input type=file> often
// carry a display name with NO extension (or a placeholder like "document"),
// so extension-only routing silently drops the file. The ContentResolver
// almost always supplies a MIME type though, so we classify on that too.
var _DOC_MIMES = new Set([
  'application/json', 'application/xml', 'application/x-yaml', 'application/yaml',
  'application/rtf', 'application/msword',
  'application/vnd.openxmlformats-officedocument.wordprocessingml.document',
  'application/vnd.ms-excel',
  'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet',
  'application/vnd.ms-powerpoint',
  'application/vnd.openxmlformats-officedocument.presentationml.presentation',
]);
/**
 * True when a picked file should go through the server-side document parser.
 * Extension first (fast, precise), then MIME fallback for extensionless
 * content:// files. `text/*` covers .txt/.md/.csv/.html/source code whose
 * name may lack a suffix on some Android pickers.
 */
function _looksLikeDoc(f) {
  if (_DOC_EXTS.has(_getFileExt(f.name))) return true;
  const mt = (f.type || '').toLowerCase();
  if (!mt) return false;
  if (mt.startsWith('text/')) return true;
  return _DOC_MIMES.has(mt);
}

// MIME → canonical extension. The SERVER's doc parser (lib/doc_parser: both
// is_supported_document and extract_document_text) dispatches PURELY on the
// filename extension — it has NO magic-byte fallback like the PDF route does.
// So an extensionless content:// file (common on Android pickers) would sail
// past the client _looksLikeDoc reroute only to be 400'd server-side. We fix
// that here rather than in the server: synthesize a supported extension on the
// upload filename from the MIME type. `text/*` subtypes we can't map default
// to .txt (the plaintext extractor handles any UTF-8 payload).
var _MIME_TO_EXT = {
  'application/json': '.json', 'application/xml': '.xml',
  'application/x-yaml': '.yaml', 'application/yaml': '.yaml',
  'application/rtf': '.txt', 'application/msword': '.doc',
  'application/vnd.openxmlformats-officedocument.wordprocessingml.document': '.docx',
  'application/vnd.ms-excel': '.xls',
  'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet': '.xlsx',
  'application/vnd.ms-powerpoint': '.ppt',
  'application/vnd.openxmlformats-officedocument.presentationml.presentation': '.pptx',
  'text/html': '.html', 'text/csv': '.csv', 'text/markdown': '.md',
  'text/xml': '.xml', 'text/plain': '.txt',
};
/**
 * Filename to send to the server so its extension-based dispatch works.
 * If the picked file already has a supported extension, keep the name as-is;
 * otherwise append an extension derived from the MIME type.
 * @returns {string} a filename ending in a server-supported extension.
 */
function _uploadDocFilename(f) {
  const name = f.name || 'document';
  if (_DOC_EXTS.has(_getFileExt(name))) return name;
  const mt = (f.type || '').toLowerCase();
  let ext = _MIME_TO_EXT[mt];
  if (!ext && mt.startsWith('text/')) ext = '.txt';
  if (!ext) ext = '.txt';  // reached only when _looksLikeDoc already matched
  return name + ext;
}

/* One classifier for the picker and drag-and-drop: every file becomes a
 * composer chip or a visible "unsupported" notice, never a silent no-op. */
function _routeComposerFile(f) {
  if (f.type === "application/pdf" || f.name.toLowerCase().endsWith(".pdf"))
    return handlePDFUpload(f);
  if (f.type.startsWith("image/"))
    return _handleImageDrop(f);
  if (_looksLikeVideo(f))
    return _handleVideoDrop(f);
  if (_isArchiveFile(f))
    return handleArchiveUpload(f);
  if (_looksLikeDoc(f))
    return handleDocUpload(f);
  const message = t('upload.unsupported', { name: f.name || '' });
  if (typeof showToast === 'function') showToast(message, 'warning');
  else debugLog(message, 'warn');
  return Promise.resolve();
}

async function handleFileUpload(e) {
  const files = Array.from(e.target.files);
  // 2026-05-06 (Option C): launch ALL uploads in parallel. Previously we
  // serialized via `for...of await` so a slow first PDF blocked everything.
  // Each call already manages its own UI state, and the server is threaded.
  const tasks = files.map(_routeComposerFile);
  e.target.value = "";  // reset picker immediately so user can queue more
  await Promise.allSettled(tasks);
}

// 2026-05-06 (Option C): PDFs upload in PARALLEL. The legacy single-flight
// `pdfProcessing` mutex serialized N PDFs, so a slow 60-page paper blocked
// every subsequent upload — making the second card look "stuck" while the
// first text-extracted. The Werkzeug server is already threaded=True, and
// each upload runs on its own request thread, so true parallelism is fine.
// `pdfProcessing` is now an integer counter for "any text parse in flight"
// (used by sendMessage's precondition + global progress bar). VLM stage is
// tracked separately via per-entry `vlmStatus`.

/** Returns true while ANY pdf entry is still in the text-extract phase. */
function _isAnyPdfTextParsing() {
  return pendingPdfTexts.some(p => p && p.method === 'parsing');
}

/** Repaint the shared progress bar based on active text-parses. */
function _refreshPdfProgressBar() {
  const pEl = document.getElementById("pdfProgress");
  const pText = document.getElementById("pdfProgressText");
  const pFill = document.getElementById("pdfProgressFill");
  if (!pEl || !pText || !pFill) return;
  const inFlight = pendingPdfTexts.filter(p => p && p.method === 'parsing');
  if (inFlight.length === 0) return;  // hidden by per-call cleanup
  pEl.style.display = "flex";
  if (inFlight.length === 1) {
    pText.textContent = `Extracting text from "${inFlight[0].name}"…`;
  } else {
    const names = inFlight.map(p => p.name.length > 18 ? p.name.slice(0, 16) + '…' : p.name);
    pText.textContent = `Extracting text from ${inFlight.length} PDFs: ${names.join(', ')}`;
  }
  pFill.style.width = "30%";
}

async function handlePDFUpload(file) {
  // Track via global counter so the send-precondition can still ask
  // "any text parses in flight?" without being a single-flight gate.
  if (typeof pdfProcessing !== 'number') pdfProcessing = 0;
  pdfProcessing += 1;
  const pEl = document.getElementById("pdfProgress"),
    pText = document.getElementById("pdfProgressText"),
    pFill = document.getElementById("pdfProgressFill");
  // Optimistic placeholder card — appears IMMEDIATELY so the user sees
  // the second/third PDF acknowledged even while the first is still parsing.
  const pdfObj = { name: file.name, text: "", pages: 0, textLength: 0, isScanned: false, method: "parsing" };
  pendingPdfTexts.push(pdfObj);
  renderImagePreviews();
  _refreshPdfProgressBar();
  try {
    const { data } = await parsePdfToServer(file, pdfObj, {
      onUpdate: () => renderImagePreviews(),
      isAlive: () => pdfObj._vlmAlive !== false,
    });
    debugLog(
      `PDF text: ${file.name} — ${data.textLength.toLocaleString()} chars, ${data.totalPages} pages`,
      "success",
    );
    renderImagePreviews();
    // Only print the per-file success line in the global bar if no other
    // parse is in flight (otherwise the multi-file message takes over).
    if (!_isAnyPdfTextParsing()) {
      const parts = [];
      if (data.textLength > 0)
        parts.push(`${data.textLength.toLocaleString()} chars text`);
      if (data.isScanned) parts.push("scanned");
      parts.push(`method: ${data.method}`);
      if (data.warnings?.length > 0) parts.push(`⚠️ ${data.warnings.join("; ")}`);
      pText.textContent = `✓ ${file.name}: ${data.totalPages} pages — ${parts.join(" · ")}`;
      pFill.style.width = "100%";
      if (data.isScanned && data.textLength < 100)
        pText.textContent = `⚠️ "${file.name}" is a scanned PDF with minimal extractable text.`;
      setTimeout(() => {
        if (!_isAnyPdfTextParsing()) pEl.style.display = "none";
      }, 3000);
    } else {
      _refreshPdfProgressBar();
    }
  } catch (err) {
    console.error(
      "[PDF] Backend parse failed for '%s':",
      file.name, err.message, err,
    );
    // Remove this PDF's placeholder entry on failure; a send that captured it
    // stops waiting and drops it.
    pdfObj.method = "failed";
    const failIdx = pendingPdfTexts.indexOf(pdfObj);
    if (failIdx >= 0) pendingPdfTexts.splice(failIdx, 1);
    renderImagePreviews();
    const is413 = err.message && (err.message.includes('413') || err.message.toLowerCase().includes('too large'));
    const reason = is413
      ? 'File too large for server (413)'
      : `Server error: ${err.message}`;
    pFill.style.width = "0%";
    pText.textContent = `⚠️ PDF parse failed for "${file.name}": ${reason}.`;
    console.error("[PDF] Upload failed — reason: %s, file: %s, size: %d bytes", reason, file.name, file.size);
    debugLog(`PDF upload failed: ${file.name} — ${reason}`, "error");
    setTimeout(() => {
      if (!_isAnyPdfTextParsing()) pEl.style.display = "none";
    }, 5000);
  } finally {
    pdfProcessing = Math.max(0, (pdfProcessing | 0) - 1);
  }
}



// ── Shared helper: process an image from drag-drop, paste or file picker ──
// Optimistic: push a preview chip IMMEDIATELY (via an object URL) so the image
// appears the instant it is selected, then compress + upload in the background
// and reconcile the entry in place. The entry carries `_status:'processing'`
// until both stages finish — sendMessage's _waitForImageProcessing() gate
// blocks on this flag so a still-decoding 2nd/3rd image is never dropped.
async function _handleImageDrop(f) {
  const imgObj = {
    base64: '', mediaType: f.type || 'image/png',
    preview: '', sizeKB: 0, _status: 'processing',
  };
  try {
    imgObj._objectUrl = URL.createObjectURL(f);
    imgObj.preview = imgObj._objectUrl;
  } catch (e) {
    debugLog('createObjectURL failed: ' + e.message, 'warn');
  }
  pendingImages.push(imgObj);
  renderImagePreviews();
  if (typeof runtimeScope._igUpdateGenButton === 'function') {
    runtimeScope._igUpdateGenButton();
  }
  await _processPendingImage(f, imgObj);
}

// Compress + upload an already-previewed image entry, mutating it in place.
async function _processPendingImage(f, imgObj) {
  try {
    const d = await compressImage(f, config.imageMaxWidth || 0);
    if (!pendingImages.includes(imgObj)) return;  // chip removed mid-flight
    imgObj.base64 = d.base64;
    imgObj.mediaType = d.mediaType;
    imgObj.sizeKB = d.sizeKB;
    if (imgObj._objectUrl) {
      try { URL.revokeObjectURL(imgObj._objectUrl); } catch (e) { /* ignore */ }
    }
    imgObj.preview = d.preview;   // canonical data URL (survives reload)
    renderImagePreviews();
    const attachment = await _ensureOwnedImageAttachment(imgObj);
    if (!_composerImageStillPending(imgObj)) {
      void Api.media.remove(attachment.attachmentId).catch((error) => {
        debugLog('Image attachment cleanup failed: ' + error.message, 'warn');
      });
    }
  } catch (e) {
    debugLog('Image processing failed: ' + e.message, 'warn');
  } finally {
    if (imgObj._objectUrl) {
      try { URL.revokeObjectURL(imgObj._objectUrl); } catch (e) { /* ignore */ }
    }
    if (pendingImages.includes(imgObj)) {
      delete imgObj._status;
      delete imgObj._objectUrl;
      renderImagePreviews();
    }
  }
}

/** Wait until optimistic image chips have durable payloads before capture. */
async function _waitForImageProcessing() {
  const deadline = Date.now() + 2 * 60 * 1000;
  while (pendingImages.some((image) => image?._status === 'processing')) {
    if (Date.now() >= deadline) break;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  const before = pendingImages.length;
  const ready = [];
  for (const image of pendingImages) {
    if (image && image._status !== 'processing' && (image.base64 || image.url)) {
      ready.push(image);
      continue;
    }
    if (image?._objectUrl) {
      try { URL.revokeObjectURL(image._objectUrl); } catch (e) { /* ignore */ }
    }
  }
  /* `pendingImages` is shared live composer state. The lazy runtime binds it
   * as a const alias of the resident array, so filtering must mutate that
   * array in place rather than rebinding the name. */
  pendingImages.splice(0, pendingImages.length, ...ready);
  if (pendingImages.length < before) {
    const message = t('upload.imageSkipped');
    if (typeof showToast === 'function') showToast(message, 'warning');
    else debugLog(message, 'warn');
    renderImagePreviews();
  }
}

// ── Video upload + analysis (P1: frames + transcript) ─────────────
// The video is processed ENTIRELY at upload time (owner ruling 2026-08-04):
// POST → durable attachment ref → background poll. A send waits only for the
// upload to establish that ref, never for frame/transcript analysis; turns stay
// small and later model requests resolve the latest server-side evidence.
var _VIDEO_EXTS = new Set(['.mp4', '.m4v', '.mov', '.webm', '.mkv', '.avi']);

function _looksLikeVideo(f) {
  const mt = (f.type || '').toLowerCase();
  if (mt.startsWith('video/')) return true;
  // Some pickers (notably .mkv) hand an empty/odd MIME — extension fallback.
  return _VIDEO_EXTS.has(_getFileExt(f.name || ''));
}

// ── Archive drop (ChatGPT-style: drop a .zip/.tar.gz on the composer) ──
// The archive is stored verbatim in a fresh managed workspace directory that
// is then mounted as a project root; nothing is extracted. The model unpacks
// it with its own workspace tools when the task needs the contents, so an
// upload is one sequential write whatever its member count. The mount reuses
// the tested set_paths path.
var _ARCHIVE_EXTS = new Set([
  '.zip', '.tar', '.tgz', '.tbz2', '.txz', '.gz', '.bz2', '.xz',
]);
function _isArchiveFile(f) {
  const mt = (f.type || '').toLowerCase();
  if (mt === 'application/zip' || mt === 'application/x-zip-compressed'
      || mt === 'application/x-tar' || mt === 'application/gzip'
      || mt === 'application/x-gzip' || mt === 'application/x-bzip2'
      || mt === 'application/x-xz') return true;
  const n = (f.name || '').toLowerCase();
  return _ARCHIVE_EXTS.has(_getFileExt(n)) || n.endsWith('.tar.gz')
    || n.endsWith('.tar.bz2') || n.endsWith('.tar.xz');
}

var _ARCHIVE_MIME_EXTS = {
  'application/zip': '.zip', 'application/x-zip-compressed': '.zip',
  'application/x-tar': '.tar', 'application/gzip': '.gz',
  'application/x-gzip': '.gz', 'application/x-bzip2': '.bz2',
  'application/x-xz': '.xz',
};
/** The server keys the stored archive on its suffix; restore one from MIME. */
function _archiveUploadName(f) {
  const name = f.name || 'archive';
  const lowered = name.toLowerCase();
  if (_ARCHIVE_EXTS.has(_getFileExt(lowered))) return name;
  return name + (_ARCHIVE_MIME_EXTS[(f.type || '').toLowerCase()] || '.zip');
}

/** Format an approximate byte count for the chip meta line. */
function _fmtBytes(b) {
  b = Math.max(0, Math.round(b || 0));
  if (b >= 1048576) return (b / 1048576).toFixed(1) + ' MB';
  if (b >= 1024) return (b / 1024).toFixed(1) + ' KB';
  return b + ' B';
}

/**
 * Drop / pick an archive on the composer. Shows a chip immediately, stores the
 * archive unextracted in a managed workspace directory, then mounts that
 * directory as a project root (reusing _addDropDirAsRoot → set_paths). The
 * chip stays `parsing` until the mount settles: a send waits for it because
 * the turn captures project roots before submission.
 */
async function handleArchiveUpload(f) {
  const uploadName = _archiveUploadName(f);
  const controller = new AbortController();
  const chip = {
    name: uploadName,
    text: '', pages: 0, textLength: f.size || 0, isScanned: false,
    method: 'parsing',
    kind: 'archive', _archive: true,
    _docIcon: Icon('archive', 22),
    _uploadAbort: controller,
  };
  pendingPdfTexts.push(chip);
  renderImagePreviews();
  const fd = new FormData();
  fd.append('file', f, uploadName);
  let data;
  try {
    data = await Api.media.storeArchive(fd, { signal: controller.signal });
    if (!data || data.ok === false || !data.path)
      throw new Error((data && (data.error || data.message)) || 'upload failed');
  } catch (e) {
    chip.method = 'failed';
    delete chip._uploadAbort;
    const idx = pendingPdfTexts.indexOf(chip);
    if (idx >= 0) pendingPdfTexts.splice(idx, 1);
    renderImagePreviews();
    if (chip._removed) return;
    const msg = String((e && e.message) || e);
    if (typeof showToast === 'function') showToast(t('archive.failed'), 'error', chip.name + ': ' + msg, 6000);
    else debugLog('Archive upload failed: ' + chip.name + ' — ' + msg, 'error');
    return;
  }
  delete chip._uploadAbort;
  Object.assign(chip, {
    textLength: data.bytes || chip.textLength,
    sizeBytes: data.bytes || chip.textLength,
    name: data.archiveName || chip.name,
    _path: data.path,
    _archivePath: data.archivePath,
  });
  if (!chip._removed) {
    // Primary root if none yet, else an extra root; existing roots are kept.
    try {
      if (typeof runtimeScope._addDropDirAsRoot !== 'function'
          && typeof window !== 'undefined'
          && typeof window.TofuModules?.prepareFeature === 'function') {
        await window.TofuModules.prepareFeature('openProjectModal');
      }
      if (typeof runtimeScope._addDropDirAsRoot === 'function') await runtimeScope._addDropDirAsRoot(data.path);
      debugLog(t('archive.stored', { name: chip.name }), 'success');
    } catch (e) {
      debugLog('Archive stored but project mount failed: ' + ((e && e.message) || e), 'warn');
    }
  }
  chip.method = 'archive';
  renderImagePreviews();
}

/* The turn records the archive like any other attachment so it stays visible
 * in the sent message, and the model learns where the unextracted bytes live.
 * It rides the file lane typed as `kind:'archive'`: never a text document. */
function _archivePayloadForSend(chip) {
  return {
    kind: 'archive',
    name: chip.name || 'archive',
    method: 'archive',
    sizeBytes: chip.sizeBytes || chip.textLength || 0,
    archivePath: chip._archivePath || '',
    workspacePath: chip._path || '',
  };
}

// Send gate: the turn captures project roots before submission, so an archive
// still uploading or mounting would be invisible to the model in this turn.
async function _waitForPendingArchives() {
  const deadline = Date.now() + 2 * 60 * 1000;
  while (pendingPdfTexts.some(p => p && p._archive && p.method === 'parsing')) {
    if (Date.now() > deadline) break;
    await new Promise(r => setTimeout(r, 100));
  }
}

function _fmtVideoDur(s) {
  s = Math.max(0, Math.round(s || 0));
  const m = Math.floor(s / 60), ss = s % 60;
  return (m < 10 ? '0' + m : m) + ':' + (ss < 10 ? '0' + ss : ss);
}

function _applyVideoAttachment(vObj, attachment) {
  if (!attachment || !attachment.attachmentId) return;
  Object.assign(vObj, attachment);
  // Pending-chip aliases only; _videoPayloadForSend emits the unified shape.
  vObj.video_id = attachment.attachmentId;
  vObj.video_url = attachment.sourceUrl || '';
  vObj.poster = attachment.previewUrl || '';
  vObj.duration_s = attachment.durationSeconds || 0;
  vObj.frame_count = attachment.frameCount || 0;
  vObj.transcript_status = attachment.transcriptStatus || 'none';
}

async function _handleVideoDrop(f) {
  const vObj = { name: f.name || 'video', sizeKB: Math.round((f.size || 0) / 1024), _status: 'uploading' };
  pendingVideos.push(vObj);
  renderImagePreviews();
  try {
    const fd = new FormData();
    fd.append('file', f);
    const up = await Api.videos.upload(fd);
    if (!up || up.ok === false || !up.video_id)
      throw new Error((up && up.error) || 'upload failed');
    _applyVideoAttachment(vObj, up.attachment || up);
    vObj.video_id = up.video_id;
    vObj._status = up.status === 'ready' ? '' : 'processing';
    renderImagePreviews();
    if (up.status !== 'ready') await _pollVideoReady(vObj);
  } catch (e) {
    if (!pendingVideos.includes(vObj)) return;  // chip removed mid-flight
    vObj._status = 'failed';
    vObj._error = String((e && e.message) || e);
    renderImagePreviews();
    debugLog(t('upload.videoFailed') + ': ' + vObj.name + ' — ' + vObj._error, 'error');
  }
}

async function _pollVideoReady(vObj) {
  while (true) {  // Retain the attachment owner until actual completion or removal.
    await new Promise(r => setTimeout(r, 4000));
    if (!pendingVideos.includes(vObj)) throw new Error('removed');
    let rec = null;
    try { rec = await Api.videos.status(vObj.video_id); } catch (_e) { rec = null; }
    if (!pendingVideos.includes(vObj)) throw new Error('removed');
    if (!rec) continue;  // transient network — keep polling
    if (rec.status === 'ready') {
      _applyVideoAttachment(vObj, rec.attachment || rec);
      delete vObj._status;
      delete vObj._phase;
      renderImagePreviews();
      debugLog('Video ready: ' + vObj.name + ' — ' + vObj.frame_count + ' frames, transcript=' + vObj.transcript_status, 'success');
      return;
    }
    if (rec.status === 'failed') throw new Error(rec.error || 'analysis failed');
    if (rec.phase && rec.phase !== vObj._phase) {
      vObj._phase = rec.phase;  // probe → persist → frames → audio
      renderImagePreviews();
    }
  }
}

function removeVideo(i) {
  const removed = pendingVideos.splice(i, 1)[0];
  if (removed?.attachmentId && Api.media?.remove) {
    void Api.media.remove(removed.attachmentId).catch((error) => {
      debugLog('Video attachment cleanup failed: ' + error.message, 'warn');
    });
  }
  renderImagePreviews();
}

function openVideoUrl(url) {
  if (!url) return;
  window.open(apiUrl(url), '_blank', 'noopener');
}

// The payload embedded into the conversation message at send time — runtime
// fields (_status/_phase/_error) stripped, everything needed for durability
// + server-side model-aware frame clamping kept.
function _videoPayloadForSend(v) {
  return {
    attachmentId: v.attachmentId || v.video_id || '',
    kind: 'video',
    name: v.name || 'video',
    status: v.status || (v._status === 'processing' ? 'processing' : 'ready'),
    mimeType: v.mimeType || '',
    sizeBytes: v.sizeBytes || 0,
    sourceUrl: v.sourceUrl || v.video_url || '',
    previewUrl: v.previewUrl || v.poster || '',
    durationSeconds: v.durationSeconds || v.duration_s || 0,
    width: v.width || 0,
    height: v.height || 0,
    frameCount: v.frameCount || v.frame_count || 0,
    avgFrameBytes: v.avgFrameBytes || 0,
    transcriptStatus: v.transcriptStatus || v.transcript_status || 'none',
  };
}

function _documentPayloadForSend(documentAttachment) {
  return {
    attachmentId: documentAttachment.attachmentId || '',
    kind: 'document',
    name: documentAttachment.name || 'document',
    status: documentAttachment.status || 'ready',
    mimeType: documentAttachment.mimeType || '',
    sizeBytes: documentAttachment.sizeBytes || 0,
    sourceUrl: documentAttachment.sourceUrl || '',
    previewUrl: documentAttachment.previewUrl || '',
    pages: documentAttachment.pages || 0,
    textChars: documentAttachment.textChars
      || documentAttachment.textLength || 0,
    method: documentAttachment.method || '',
  };
}

// Send gate: wait only until the upload has a durable reference. Analysis is
// a server-owned dependency and may continue after the turn is submitted.
async function _waitForPendingVideos() {
  const deadline = Date.now() + 2 * 60 * 1000;
  while (pendingVideos.some(v => v && v._status === 'uploading')) {
    if (Date.now() > deadline) break;
    await new Promise(r => setTimeout(r, 100));
  }
  const before = pendingVideos.length;
  const readyVideos = pendingVideos.filter(v =>
    v && v.attachmentId && v._status !== 'failed');
  pendingVideos.splice(0, pendingVideos.length, ...readyVideos);
  if (pendingVideos.length < before) {
    const msg = t('upload.videoSkipped');
    if (typeof showToast === 'function') showToast(msg, 'warning');
    else debugLog(msg, 'warn');
    renderImagePreviews();
  }
}

// ── Document upload (Word, Excel, PPT, plain text) → server-side parse ──
// Optimistic like PDFs: the chip appears at once in the `parsing` state (a send
// waits for it), removing the chip aborts the request, and a failure removes
// the chip with a visible reason. Indexing a large text can take a long time.
async function handleDocUpload(file) {
  const pEl = document.getElementById("pdfProgress"),
    pText = document.getElementById("pdfProgressText"),
    pFill = document.getElementById("pdfProgressFill");
  if (pEl) pEl.style.display = "flex";
  if (pText) pText.textContent = `Parsing "${file.name}"…`;
  if (pFill) pFill.style.width = "10%";

  // The server dispatches on the filename extension only, so ensure the
  // uploaded part carries a supported one (Android content:// names may lack
  // an extension entirely). Icons follow the effective extension too.
  const uploadName = _uploadDocFilename(file);
  const ext = _getFileExt(uploadName);
  const iconMap = {'.docx':Icon('file',22), '.pptx':Icon('slides',22), '.xlsx':Icon('fileSheet',22), '.txt':Icon('file',22), '.md':Icon('file',22),
                   '.csv':Icon('fileSheet',22), '.json':Icon('fileCode',22), '.xml':Icon('fileCode',22), '.py':Icon('fileCode',22), '.js':Icon('fileCode',22),
                   '.html':Icon('fileCode',22), '.yaml':Icon('cog',22), '.yml':Icon('cog',22)};
  const icon = iconMap[ext] || Icon('file',22);
  const controller = new AbortController();
  const docObj = {
    name: file.name || uploadName, text: "", pages: 0, textLength: 0,
    isScanned: false, method: "parsing", _docIcon: icon,
    _uploadAbort: controller,
  };
  pendingPdfTexts.push(docObj);
  renderImagePreviews();

  try {
    const formData = new FormData();
    formData.append("file", file, uploadName);
    const data = await Api.media.upload(formData, { signal: controller.signal });
    const attachment = data && data.attachment;
    if (!attachment || !attachment.attachmentId)
      throw new Error((data && data.error) || "Attachment indexing failed");
    delete docObj._uploadAbort;
    if (docObj._removed) {
      // Removed while the response was already in flight: release the copy.
      docObj.method = "failed";
      void Api.media.remove(attachment.attachmentId).catch((error) => {
        debugLog('Document attachment cleanup failed: ' + error.message, 'warn');
      });
      if (pEl) pEl.style.display = "none";
      return;
    }
    // Mutate in place: a send that captured the chip mid-upload holds this object.
    Object.assign(docObj, attachment, {
      name: attachment.name || docObj.name,
      text: "",
      pages: attachment.pages || 1,
      textLength: attachment.textChars || 0,
      isScanned: false,
      method: attachment.method || ext,
    });
    renderImagePreviews();
    _vlmSaveState();  // Persist doc upload for refresh recovery

    if (pFill) pFill.style.width = "100%";
    const sizeStr = docObj.textLength >= 1024
      ? `${(docObj.textLength / 1024).toFixed(1)}KB` : `${docObj.textLength} chars`;
    const parts = [sizeStr];
    if (data.warnings?.length) parts.push(`⚠️ ${data.warnings.join("; ")}`);
    if (pText) pText.textContent = `✓ ${file.name}: ${parts.join(" · ")}`;
    debugLog(`Doc parsed: ${file.name} — ${sizeStr}, method: ${data.method}`, "success");
    setTimeout(() => { if (pEl) pEl.style.display = "none"; }, 2500);
  } catch (err) {
    delete docObj._uploadAbort;
    docObj.method = "failed";
    const failIdx = pendingPdfTexts.indexOf(docObj);
    if (failIdx >= 0) pendingPdfTexts.splice(failIdx, 1);
    renderImagePreviews();
    if (docObj._removed) {
      if (pEl) pEl.style.display = "none";
      return;
    }
    console.warn("[Doc] Parse failed:", err.message);
    if (pText) pText.textContent = `⚠️ Failed to parse "${file.name}": ${err.message}`;
    if (pFill) pFill.style.width = "0%";
    setTimeout(() => { if (pEl) pEl.style.display = "none"; }, 4000);
  }
}

function renderImagePreviews() {
  const removeLabel = escapeHtml(t('common.remove'));
  const removeIcon = Icon('x', 11, 'display:block;vertical-align:0');
  let html = "";
  html += pendingPdfTexts
    .map((pdf, i) => {
      const sizeStr = pdf._archive
        ? _fmtBytes(pdf.textLength)
        : pdf.textLength >= 1024
          ? `${(pdf.textLength / 1024).toFixed(1)}KB`
          : `${pdf.textLength} chars`;
      const badge = pdf.isScanned ? " (scanned)" : "";
      // VLM status indicator
      const vlmS = pdf.vlmStatus || "";
      const vlmBadge =
        vlmS === "parsing"
          ? `<div class="pdf-vlm-badge parsing">${Icon('refresh',11)} VLM ${pdf.vlmProgress || "..."}</div>`
          : vlmS === "done"
            ? `<div class="pdf-vlm-badge done">${Icon('file',11)} VLM</div>`
            : vlmS === "failed" || vlmS === "timeout"
              ? `<div class="pdf-vlm-badge failed" title="${escapeHtml(pdf.vlmError || '')}">${Icon('zap',11)} VLM</div>`
              : "";
      const methodLabel = pdf.method === "vlm" ? "VLM" : (pdf._archive ? "ZIP" : "TEXT");
      const docIcon = pdf._docIcon || Icon('file',22);
      // An archive chip reports its stored size, not a text parse.
      const archiveMeta = pdf._archive
        ? (pdf.method === 'parsing'
            ? t('archive.uploading')
            : `${sizeStr} · ${t('archive.notExtracted')}`)
        : (pdf.method === 'parsing'
            ? t('upload.processing')
            : `${pdf.pages}p · ${sizeStr}${badge}`);
      return `<div class="img-preview pdf-text-card${pdf._archive ? ' archive-card' : ''}" data-tofu-action="previewPendingPdfText(${i})"><div class="pdf-text-card-inner"><div class="pdf-text-icon">${docIcon}</div><div class="pdf-text-info"><div class="pdf-text-name" title="${escapeHtml(pdf.name)}">${escapeHtml(pdf.name)}</div><div class="pdf-text-meta">${archiveMeta}</div>${vlmBadge}</div></div><button type="button" class="remove-img" aria-label="${removeLabel}" title="${removeLabel}" data-tofu-action="event.stopPropagation();removePdfText(${i})">${removeIcon}</button><div class="img-size">${methodLabel}</div></div>`;
    })
    .join("");
  html += pendingImages
    .map((img, i) => {
      const isPdf = !!img.pdfPage;
      const srcMap = {
        clip_render: "CLIP",
        vector_clip: "VEC",
        page_render: "SCAN",
        embedded: "RAW",
        pixmap_fallback: "PIX",
        pymupdf4llm: "FIG",
        figure_page_render: "FIG",
      };
      const srcLabel = srcMap[img.pdfImageSource] || (isPdf ? "PDF" : "");
      const label = isPdf
        ? `P${img.pdfPage}/${img.pdfTotal} · ${img.sizeKB}KB`
        : `${img.sizeKB || "?"}KB`;
      const tip = img.caption
        ? `Page ${img.pdfPage}: ${img.caption}`.replace(/"/g, "&quot;")
        : isPdf
          ? `PDF page ${img.pdfPage}`
          : "";
      const processing = img._status === 'processing';
      const overlay = processing
        ? `<div class="img-processing-overlay"><div class="img-processing-spinner"></div></div>`
        : "";
      const dragAttr = processing ? "" : ' draggable="true"';
      return `<div class="img-preview${isPdf ? " pdf-page" : ""}${processing ? " img-processing" : ""}"${dragAttr} data-img-idx="${i}" ${tip ? `title="${tip}"` : ""}  data-tofu-action="previewPendingImage(${i})"><img src="${img.preview}" alt="preview" draggable="false">${overlay}${srcLabel ? `<div class="pdf-badge">${srcLabel}</div>` : ""}<button type="button" class="remove-img" aria-label="${removeLabel}" title="${removeLabel}" data-tofu-action="event.stopPropagation();removeImage(${i})">${removeIcon}</button><div class="img-size">${processing ? t('upload.processing') || '…' : label}</div></div>`;
    })
    .join("");
  html += pendingVideos
    .map((v, i) => {
      const busy = v._status === 'uploading' || v._status === 'processing';
      const failed = v._status === 'failed';
      const statusLabel = v._status === 'uploading'
        ? t('upload.videoUploading')
        : v._status === 'processing'
          ? t('upload.videoProcessing') + (v._phase ? ' · ' + v._phase : '')
          : failed ? t('upload.videoFailed') : '';
      const meta = failed ? (v._error || statusLabel)
        : busy ? statusLabel
        : (_fmtVideoDur(v.duration_s) + ' · ' + (v.frame_count || 0) + ' ' + t('upload.videoFrames')
           + (v.transcript ? ' · ' + t('upload.videoTranscript') : ''));
      const thumb = v.poster
        ? `<img src="${apiUrl(v.poster)}" alt="video" draggable="false">`
        : '';
      const click = (!busy && !failed && v.video_url)
        ? ` data-tofu-action="openVideoUrl('${String(v.video_url).replace(/'/g, "\\'")}')"` : '';
      const overlay = busy
        ? `<div class="img-processing-overlay"><div class="img-processing-spinner"></div></div>` : '';
      return `<div class="img-preview video-chip${failed ? ' video-failed' : ''}"${click} title="${escapeHtml(v.name)}">${thumb}${overlay}<div class="pdf-badge">VIDEO</div><button type="button" class="remove-img" aria-label="${removeLabel}" title="${removeLabel}" data-tofu-action="event.stopPropagation();removeVideo(${i})">${removeIcon}</button><div class="img-size">${escapeHtml(meta)}</div></div>`;
    })
    .join("");
  const targetEl = document.getElementById("imagePreviews");
  if (targetEl) targetEl.innerHTML = html;
  if (typeof updateSendButton === 'function') updateSendButton();
}
function removeImage(i) {
  const gone = pendingImages.splice(i, 1)[0];
  if (gone && gone._objectUrl) {
    try { URL.revokeObjectURL(gone._objectUrl); } catch (e) { /* ignore */ }
  }
  if (gone?.attachmentId && !_composerImageStillPending(gone)) {
    void Api.media.remove(gone.attachmentId).catch((error) => {
      debugLog('Image attachment cleanup failed: ' + error.message, 'warn');
    });
  }
  renderImagePreviews();
  if (typeof runtimeScope._igUpdateGenButton === 'function') {
    runtimeScope._igUpdateGenButton();
  }
}

// ── Drag-to-reorder image preview chips ──────────────
// Image chips carry draggable="true" + data-img-idx. We move the dragged
// entry within pendingImages on drop. Document-level delegation is used so
// the handlers survive renderImagePreviews()'s innerHTML rebuilds.
var _imgDragFromIdx = null;
// Floating dashed-square indicator that trails the cursor during a reorder
// drag (desktop mouse), positioned just below-right of the pointer like a
// subscript. Created on dragstart, moved on dragover, removed on dragend/drop.
var _imgDragGhost = null;
function _imgDragGhostShow() {
  if (_imgDragGhost) return;
  _imgDragGhost = document.createElement('div');
  _imgDragGhost.className = 'img-drag-ghost';
  document.body.appendChild(_imgDragGhost);
}
function _imgDragGhostMove(x, y) {
  if (!_imgDragGhost || (!x && !y)) return;  // (0,0) fires on drag-end in some browsers
  _imgDragGhost.style.left = (x + 14) + 'px';
  _imgDragGhost.style.top = (y + 14) + 'px';
}
function _imgDragGhostHide() {
  if (_imgDragGhost) {
    try { _imgDragGhost.remove(); } catch (_e) { /* ignore */ }
    _imgDragGhost = null;
  }
}
function _imgChipFrom(target) {
  const chip = target && target.closest ? target.closest('.img-preview[data-img-idx]') : null;
  if (!chip) return null;
  // Only chips inside an image-previews container are reorderable images
  // (pdf-text-card lacks data-img-idx, so closest already filters those out).
  const idx = parseInt(chip.dataset.imgIdx, 10);
  return Number.isInteger(idx) ? { chip, idx } : null;
}
document.addEventListener('dragstart', (e) => {
  const hit = _imgChipFrom(e.target);
  if (!hit) return;
  _imgDragFromIdx = hit.idx;
  hit.chip.classList.add('img-dragging');
  _imgDragGhostShow();
  _imgDragGhostMove(e.clientX, e.clientY);
  if (e.dataTransfer) {
    e.dataTransfer.effectAllowed = 'move';
    // Required for Firefox to initiate the drag.
    try { e.dataTransfer.setData('text/plain', String(hit.idx)); } catch (_e) { /* ignore */ }
  }
});
document.addEventListener('dragend', (e) => {
  const hit = _imgChipFrom(e.target);
  if (hit) hit.chip.classList.remove('img-dragging');
  document.querySelectorAll('.img-preview.img-drop-target')
    .forEach((el) => el.classList.remove('img-drop-target'));
  _imgDragGhostHide();
  _imgDragFromIdx = null;
});
document.addEventListener('dragover', (e) => {
  if (_imgDragFromIdx === null) return;
  // A reorder drag is in flight → accept it EVERYWHERE, not only when the
  // pointer is over a sibling chip. dropEffect='move' is what makes the OS
  // show the reposition ("move") cursor; if dragover goes unhandled over the
  // gaps between chips or the surrounding input area, the browser falls back
  // to the no-drop/copy cursor and the gesture feels like a file upload
  // instead of a reposition. Highlight still tracks only the chip under it.
  e.preventDefault();  // allow drop → keeps the move cursor across the whole drag
  if (e.dataTransfer) e.dataTransfer.dropEffect = 'move';
  _imgDragGhostMove(e.clientX, e.clientY);
  const hit = _imgChipFrom(e.target);
  document.querySelectorAll('.img-preview.img-drop-target')
    .forEach((el) => { if (!hit || el !== hit.chip) el.classList.remove('img-drop-target'); });
  if (hit && hit.idx !== _imgDragFromIdx) hit.chip.classList.add('img-drop-target');
});
document.addEventListener('drop', (e) => {
  if (_imgDragFromIdx === null) return;
  // A reorder drag is in flight. Because dragover now accepts the drop
  // EVERYWHERE (to keep the move cursor), we MUST also swallow the drop
  // everywhere — otherwise releasing over the #userInput textarea (or any
  // gap) runs the browser's native text-drop default and inserts our
  // text/plain index payload straight into the input box. Reordering must
  // NEVER mutate anything but the chip order.
  e.preventDefault();
  e.stopPropagation();
  _imgDragGhostHide();
  const from = _imgDragFromIdx;
  _imgDragFromIdx = null;
  const hit = _imgChipFrom(e.target);
  // Off-chip release → no move, just repaint (drop already swallowed above).
  if (!hit || from < 0 || from >= pendingImages.length || hit.idx === from) {
    renderImagePreviews();
    return;
  }
  const moved = pendingImages.splice(from, 1)[0];
  pendingImages.splice(hit.idx, 0, moved);
  renderImagePreviews();
}, true);  // capture: run before the full-page file-drop handler
function removePdfText(i) {
  const entry = pendingPdfTexts[i];
  if (entry) {
    entry._vlmAlive = false; // Kill VLM polling for this entry
    entry._removed = true;
    entry._uploadAbort?.abort();
  }
  if (entry?._vlmTaskId && Api.pdf?.vlmCancel) {
    void Api.pdf.vlmCancel(entry._vlmTaskId).catch((error) => {
      debugLog('VLM task cancellation failed: ' + error.message, 'warn');
    });
  }
  pendingPdfTexts.splice(i, 1);
  if (entry?.attachmentId && Api.media?.remove) {
    void Api.media.remove(entry.attachmentId).catch((error) => {
      debugLog('Document attachment cleanup failed: ' + error.message, 'warn');
    });
  }
  renderImagePreviews();
  _vlmSaveState();  // Update persistence
}

// ── VLM PDF async parse (shared core) ────────────────

/**
 * Shared VLM polling loop — used by both fresh parse and refresh-resume.
 * @param entry    - pdf entry object to mutate
 * @param taskId   - server task ID
 * @param isAlive  - () => boolean
 * @param onUpdate - () => void
 */
async function _vlmPollTask(entry, taskId, isAlive, onUpdate) {
  for (let i = 0; i < 150; i++) {
    await new Promise((r) => setTimeout(r, 2000));
    if (!isAlive()) { _vlmSaveState(); return; }
    try {
      const task = await Api.pdf.vlmPoll(taskId);
      if (!task) break;
      if (task.status === "processing") {
        entry.vlmStatus = "parsing";
        entry.vlmProgress = task.progress;
        onUpdate();
        continue;
      }
      if (task.status === "done" && task.result) {
        // Quality gate: count pipe-tables in old vs new text
        const countTables = (s) => (s.match(/^\|.+\|$/gm) || []).length;
        const oldTables = countTables(entry.text || "");
        const newTables = countTables(task.result);
        if (oldTables > 2 && newTables === 0) {
          console.warn(
            `[VLM] ${entry.name}: VLM result dropped ${oldTables} table rows → keeping original`,
          );
          entry.vlmStatus = "done-skipped";
          onUpdate();
          debugLog(
            `[VLM] ${entry.name}: VLM dropped tables (${oldTables}→${newTables}), kept original`,
            "warn",
          );
          return;
        }
        entry.text = task.result;
        entry.textLength = task.textLength || task.result.length;
        entry.method = "vlm";
        entry.vlmStatus = "done";
        onUpdate();
        debugLog(
          `[VLM] ${entry.name}: upgraded to VLM parse, ${entry.textLength} chars`,
        );
        return;
      }
      if (task.status === "error") {
        console.warn("[VLM] parse error:", task.error);
        entry.vlmStatus = "failed";
        entry.vlmError = errorEnvelopeMessage(task.error);
        onUpdate();
        return;
      }
    } catch (pollErr) {
      console.warn("[VLM] poll error:", pollErr);
    }
  }
  // timeout
  entry.vlmStatus = "timeout";
  onUpdate();
}

// Generic VLM parse: works for both main input and edit mode.
// @param file      - File object
// @param entry     - pdf entry object to mutate (vlmStatus, text, etc.)
// @param isAlive   - () => boolean, returns false if entry was removed/cancelled
// @param onUpdate  - () => void, called after each entry mutation to refresh UI
runtimeScope._vlmParseEntry = async function(file, entry, isAlive, onUpdate) {
  if (!entry) return;
  entry.vlmStatus = "parsing";
  onUpdate();
  _vlmSaveState();
  try {
    const fd = new FormData();
    fd.append("file", file);
    let startData;
    try {
      startData = await Api.pdf.vlmStart(fd);
    } catch (startErr) {
      console.warn("[VLM] start failed:", startErr.message);
      entry.vlmStatus = "unavailable";
      onUpdate();
      _vlmSaveState();
      return;
    }
    const { taskId } = (startData || {});
    if (!taskId) {
      entry.vlmStatus = "unavailable";
      onUpdate();
      _vlmSaveState();
      return;
    }
    // Persist taskId so we can reconnect after page refresh
    entry._vlmTaskId = taskId;
    _vlmSaveState();
    // Poll for result using shared loop
    await _vlmPollTask(entry, taskId, isAlive, onUpdate);
    _vlmSaveState();
  } catch (err) {
    console.warn("[VLM] error:", err);
    if (isAlive()) {
      entry.vlmStatus = "unavailable";
      onUpdate();
      _vlmSaveState();
    }
  }
};
/* ===== migrated source: upload_preview.js ===== */
/* ════════════════════════════════════
   upload_preview.js — attachment preview modals
   Extracted from upload.js (2026-07). The preview/modal DOM layer:
   previewPendingImage/PdfText, openImagePreview,
   openTextPreview, closePreview + the truncation-bar click delegation.
   (The per-tool-row "model view" button + its delegations were removed on
   2026-07-28 per owner directive — the round-scoped debug panel covers it.)
   Plain window-scope concatenation (NOT an
   IIFE) — called at runtime from action handlers, the composer, and typed
   ConversationSurface adapters;
   load order is free (before main.js). Uses global escapeHtml / getActiveConv /
   getToolRoundsFromMsg / _getToolDisplay / _renderToolGroupsHTML / Icon.
   ════════════════════════════════════ */

// ══════════════════════════════════════════════════════
//  Preview functions
// ══════════════════════════════════════════════════════
function previewPendingImage(i) {
  const img = pendingImages[i];
  if (!img || !img.preview) return;
  openImagePreview(img.preview);
}
// Preview text stays server-side after the unified attachment ingest; fetch
// the parsed chunks on demand instead of relying on a client-side copy.
const _PREVIEW_TEXT_CAP = 200000;
async function previewPendingPdfText(i) {
  const pdf = pendingPdfTexts[i];
  if (!pdf) return;
  const _t = (typeof t === "function") ? t : (k, d) => d;
  // An archive chip has no extracted-text body to preview — its value is the
  // on-disk tree. Open the project browser at the extracted folder instead.
  if (pdf._archive) {
    if (pdf._path) {
      try {
        if (typeof runtimeScope.browseDirectory !== 'function'
            && typeof window !== 'undefined'
            && typeof window.TofuModules?.prepareFeature === 'function') {
          await window.TofuModules.prepareFeature('openProjectModal');
        }
        if (typeof runtimeScope.openProjectModal === 'function') {
          runtimeScope.openProjectModal();
        }
        if (typeof runtimeScope.browseDirectory === 'function') {
          runtimeScope.browseDirectory(pdf._path);
        }
      } catch (_e) { /* best-effort */ }
    }
    return;
  }
  const sizeStr =
    pdf.textLength >= 1024
      ? `${(pdf.textLength / 1024).toFixed(1)}KB`
      : `${pdf.textLength} chars`;
  const title = `📄 ${pdf.name}`;
  const meta = `${pdf.pages} pages · ${sizeStr}`;
  let text = pdf.text || "";
  if (String(text).trim() || !pdf.attachmentId ||
      !(typeof Api !== "undefined" && Api.knowledge && Api.knowledge.content)) {
    openTextPreview(title, meta, text);
    return;
  }
  openTextPreview(title, meta, _t("knowledge.contentLoading", "Loading…"));
  try {
    const data = await Api.knowledge.content(pdf.attachmentId, 0, 200);
    const chunks = (data && data.chunks) || [];
    text = chunks
      .map((c) => {
        const section = String((c && c.section) || "").trim();
        const content = String((c && c.content) || "");
        return section ? `[${section}]\n${content}` : content;
      })
      .filter((part) => part.trim())
      .join("\n\n");
    if (text.length > _PREVIEW_TEXT_CAP)
      text = `${text.slice(0, _PREVIEW_TEXT_CAP)}\n[preview truncated]`;
  } catch (e) {
    console.warn("[Preview] content fetch failed:", e && e.message);
    text = "";
  }
  openTextPreview(title, meta, text);
}

/* The overlay is a viewer, not a poster. Fitting the whole bitmap into the
 * viewport made a tall page render SMALLER than the same image in the message
 * body, so "enlarge" read as a zoom-out and there was no way back to 1:1. Two
 * explicit modes now exist:
 *   natural — as wide as the viewport allows, never upscaled above 1:1; a
 *             taller-than-viewport bitmap scrolls instead of shrinking.
 *   whole   — the entire bitmap inside the viewport, for an overview.
 * Click/Enter toggles between them, so the clicked image is always at least
 * as large as the inline render and 1:1 is always reachable. */
function _previewImageViewport() {
  return {
    width: Math.max(120, Math.round((window.innerWidth || 1200) * 0.92)),
    height: Math.max(120, Math.round((window.innerHeight || 900) * 0.86)),
  };
}
function _previewImageResize(image, scale) {
  image.style.width = `${Math.round((image.naturalWidth || 0) * scale)}px`;
  image.style.height = `${Math.round((image.naturalHeight || 0) * scale)}px`;
}
function _previewImageNatural(image) {
  const naturalWidth = image.naturalWidth || 0;
  if (!naturalWidth || !(image.naturalHeight || 0)) return;
  const viewport = _previewImageViewport();
  _previewImageResize(image, Math.min(1, viewport.width / naturalWidth));
  image.classList.remove("preview-image--whole");
}
function _previewImageWhole(image) {
  const naturalWidth = image.naturalWidth || 0;
  const naturalHeight = image.naturalHeight || 0;
  if (!naturalWidth || !naturalHeight) return;
  const viewport = _previewImageViewport();
  _previewImageResize(image, Math.min(
    1, viewport.width / naturalWidth, viewport.height / naturalHeight,
  ));
  image.classList.add("preview-image--whole");
}
function togglePreviewImageZoom(image) {
  if (image.classList.contains("preview-image--whole")) _previewImageNatural(image);
  else _previewImageWhole(image);
}
function openImagePreview(src) {
  if (!src) return;
  const body = document.getElementById("previewBody");
  const modal = document.getElementById("previewModal");
  if (!body || !modal) return;
  /* Reuse the close button across opens. Rebuilding it would remove the
   * currently focused node, and the browser's focus fixup then lands on the
   * now-focusable preview image instead of on the close control. */
  let close = body.querySelector(".preview-close-btn");
  if (!close) {
    close = document.createElement("button");
    close.type = "button";
    close.className = "preview-close-btn";
    close.dataset.tofuAction = "closePreview()";
    close.setAttribute("aria-label", typeof t === 'function' ? t('common.close') : 'Close');
    close.textContent = "✕";
  }
  const image = document.createElement("img");
  image.src = String(src);
  image.alt = "Preview";
  image.className = "preview-image";
  image.tabIndex = 0;
  image.setAttribute("role", "button");
  image.title = typeof t === 'function' ? t('markdown.previewImage') : 'Enlarge image';
  _previewImageNatural(image);
  image.addEventListener("load", () => {
    if (image.isConnected && !image.classList.contains("preview-image--whole")) {
      _previewImageNatural(image);
    }
  }, { once: true });
  image.addEventListener("click", () => togglePreviewImageZoom(image));
  image.addEventListener("keydown", (event) => {
    if (event.key !== "Enter" && event.key !== " ") return;
    event.preventDefault();
    togglePreviewImageZoom(image);
  });
  for (const child of Array.from(body.children)) {
    if (child !== close) child.remove();
  }
  if (close.parentElement !== body) body.prepend(close);
  body.append(image);
  showAttachmentPreview(document, typeof t === 'function' ? t('markdown.previewTitle') : 'Attachment preview');
}
function openTextPreview(title, meta, text) {
  // Last-line-of-defence: an empty / whitespace-only body would render an
  //   empty <pre>, collapsing the flex panel to just its header — the "single
  //   bar" popup bug. ANY caller passing empty text (e.g. an inject row whose
  //   previews resolved to "") must still show a visible, localized note so the
  //   modal never degenerates. Row-agnostic on purpose.
  const _t = (typeof t === "function") ? t : (k, d) => d;
  const body = (text != null && String(text).trim())
    ? escapeHtml(text)
    : `<span class="preview-text-empty">${escapeHtml(_t("tool.noContent", "No content returned."))}</span>`;
  document.getElementById("previewBody").innerHTML =
    `<button class="preview-close-btn" data-tofu-action="closePreview()" aria-label="Close">✕</button><div class="preview-text-panel"><div class="preview-text-header"><span class="preview-text-title">${escapeHtml(title)}</span><span class="preview-text-meta">${escapeHtml(meta)}</span></div><pre class="preview-text-body">${body}</pre></div>`;
  showAttachmentPreview(document, typeof t === 'function' ? t('markdown.previewTitle') : 'Attachment preview');
}
function closePreview() {
  closeAttachmentPreview(document);
}

// BEGIN GENERATED LAZY RUNTIME PORTS — upload
runtimeScope._vlmSaveState = _vlmSaveState;
runtimeScope._vlmClearState = _vlmClearState;
runtimeScope._vlmRestoreState = _vlmRestoreState;
runtimeScope._handleImageDrop = _handleImageDrop;
runtimeScope.handlePDFUpload = handlePDFUpload;
runtimeScope.handleArchiveUpload = handleArchiveUpload;
runtimeScope.handleDocUpload = handleDocUpload;
runtimeScope._routeComposerFile = _routeComposerFile;
runtimeScope.processImageFile = processImageFile;
runtimeScope._ensureOwnedImageAttachment = _ensureOwnedImageAttachment;
runtimeScope.renderImagePreviews = renderImagePreviews;
runtimeScope._waitForImageProcessing = _waitForImageProcessing;
runtimeScope._waitForPendingArchives = _waitForPendingArchives;
runtimeScope._waitForPendingVideos = _waitForPendingVideos;
runtimeScope._archivePayloadForSend = _archivePayloadForSend;
runtimeScope._documentPayloadForSend = _documentPayloadForSend;
runtimeScope._videoPayloadForSend = _videoPayloadForSend;
runtimeScope.openImagePreview = openImagePreview;
runtimeScope.openTextPreview = openTextPreview;
// END GENERATED LAZY RUNTIME PORTS
// BEGIN GENERATED LAZY RUNTIME ACTIONS — upload
runtimeScope.closePreview = closePreview;
runtimeScope.handleFileUpload = handleFileUpload;
runtimeScope.openVideoUrl = openVideoUrl;
runtimeScope.previewPendingImage = previewPendingImage;
runtimeScope.previewPendingPdfText = previewPendingPdfText;
runtimeScope.removeImage = removeImage;
runtimeScope.removePdfText = removePdfText;
runtimeScope.removeVideo = removeVideo;
// END GENERATED LAZY RUNTIME ACTIONS
