/* ===== migrated source: upload_proxy.js ===== */
/* Demand-loaded proxy for file upload, image shrink, PDF/VLM, archive, and video
 * pipelines (`upload-runtime.generated.js`, ~55 KiB). Ordinary text chats and
 * fresh boots with no pending VLM session pay zero chunk download cost. */

var pendingPdfTexts = [];
var pendingVideos = [];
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
var _ARCHIVE_EXTS_PROXY = new Set([
  '.zip', '.tar', '.tgz', '.tbz2', '.txz', '.gz', '.bz2', '.xz',
]);

function _getFileExt(name) {
  const s = String(name || '');
  const i = s.lastIndexOf('.');
  return i >= 0 ? s.slice(i).toLowerCase() : '';
}

function _isArchiveFile(f) {
  const mt = (f?.type || '').toLowerCase();
  if (mt === 'application/zip' || mt === 'application/x-zip-compressed'
      || mt === 'application/x-tar' || mt === 'application/gzip'
      || mt === 'application/x-gzip' || mt === 'application/x-bzip2'
      || mt === 'application/x-xz') return true;
  const n = (f?.name || '').toLowerCase();
  return _ARCHIVE_EXTS_PROXY.has(_getFileExt(n)) || n.endsWith('.tar.gz')
    || n.endsWith('.tar.bz2') || n.endsWith('.tar.xz');
}

let _uploadLoadPromise = null;
let _uploadLoaded = false;

function _ensureUploadRuntime() {
  if (_uploadLoaded) return Promise.resolve();
  if (!_uploadLoadPromise) {
    const loader = runtimeScope._loadUploadRuntime;
    if (typeof loader !== 'function') {
      return Promise.reject(new Error('Upload runtime loader is unavailable'));
    }
    _uploadLoadPromise = Promise.resolve(loader()).then(() => {
      _uploadLoaded = true;
    }, (error) => {
      _uploadLoadPromise = null;
      throw error;
    });
  }
  return _uploadLoadPromise;
}

function _vlmSaveState() {
  if (_uploadLoaded) return runtimeScope._vlmSaveState?.();
  if (pendingPdfTexts.length === 0) _vlmClearState();
}

function _vlmClearState() {
  if (_uploadLoaded) return runtimeScope._vlmClearState?.();
  try { sessionStorage.removeItem('tofu_vlm_pending'); } catch (_e) { /* ignore */ }
}

async function _vlmRestoreState() {
  let hasSaved = false;
  try {
    const raw = sessionStorage.getItem('tofu_vlm_pending')
      || sessionStorage.getItem('chatui_vlm_pending');
    hasSaved = Boolean(raw && raw !== '[]');
  } catch (_e) { hasSaved = false; }
  if (!hasSaved && !_uploadLoaded) return;
  await _ensureUploadRuntime();
  return runtimeScope._vlmRestoreState?.();
}

function renderImagePreviews() {
  if (_uploadLoaded) return runtimeScope.renderImagePreviews?.();
  if (pendingImages.length === 0 && pendingPdfTexts.length === 0 && pendingVideos.length === 0) {
    const c = document.getElementById('imagePreviews');
    if (c) c.innerHTML = '';
    return;
  }
  void _ensureUploadRuntime().then(() => runtimeScope.renderImagePreviews?.());
}

async function _waitForImageProcessing() {
  if (!_uploadLoaded && pendingImages.length === 0) return;
  await _ensureUploadRuntime();
  return runtimeScope._waitForImageProcessing?.();
}

async function _waitForPendingArchives() {
  if (!_uploadLoaded && !pendingPdfTexts.some((e) => e?._archive)) return;
  await _ensureUploadRuntime();
  return runtimeScope._waitForPendingArchives?.();
}

async function _waitForPendingVideos() {
  if (!_uploadLoaded && pendingVideos.length === 0) return;
  await _ensureUploadRuntime();
  return runtimeScope._waitForPendingVideos?.();
}

function _archivePayloadForSend(archive) {
  if (_uploadLoaded && typeof runtimeScope._archivePayloadForSend === 'function') {
    return runtimeScope._archivePayloadForSend(archive);
  }
  return archive;
}

function _documentPayloadForSend(entry) {
  if (_uploadLoaded && typeof runtimeScope._documentPayloadForSend === 'function') {
    return runtimeScope._documentPayloadForSend(entry);
  }
  return entry;
}

function _videoPayloadForSend(entry) {
  if (_uploadLoaded && typeof runtimeScope._videoPayloadForSend === 'function') {
    return runtimeScope._videoPayloadForSend(entry);
  }
  return entry;
}

async function handleFileUpload(e) {
  const input = e?.target;
  const files = input?.files ? Array.from(input.files) : [];
  if (input) input.value = '';
  if (!files.length) return;
  await _ensureUploadRuntime();
  return runtimeScope.handleFileUpload?.({ target: { files, value: '' } });
}

async function _handleImageDrop(file) {
  await _ensureUploadRuntime();
  return runtimeScope._handleImageDrop?.(file);
}

async function handlePDFUpload(file) {
  await _ensureUploadRuntime();
  return runtimeScope.handlePDFUpload?.(file);
}

async function handleArchiveUpload(file) {
  await _ensureUploadRuntime();
  return runtimeScope.handleArchiveUpload?.(file);
}

async function handleDocUpload(file) {
  await _ensureUploadRuntime();
  return runtimeScope.handleDocUpload?.(file);
}

async function _routeComposerFile(file) {
  await _ensureUploadRuntime();
  return runtimeScope._routeComposerFile?.(file);
}

async function processImageFile(file) {
  await _ensureUploadRuntime();
  return runtimeScope.processImageFile?.(file);
}

async function _ensureOwnedImageAttachment(image, signal) {
  if (image.attachmentId) return { kind: 'image', attachmentId: image.attachmentId };
  await _ensureUploadRuntime();
  return runtimeScope._ensureOwnedImageAttachment(image, signal);
}

async function openVideoUrl(url) {
  await _ensureUploadRuntime();
  return runtimeScope.openVideoUrl?.(url);
}

async function removeImage(i) {
  if (_uploadLoaded) return runtimeScope.removeImage?.(i);
  pendingImages.splice(i, 1);
  renderImagePreviews();
}

async function removePdfText(i) {
  if (_uploadLoaded) return runtimeScope.removePdfText?.(i);
  pendingPdfTexts.splice(i, 1);
  renderImagePreviews();
}

async function removeVideo(i) {
  if (_uploadLoaded) return runtimeScope.removeVideo?.(i);
  pendingVideos.splice(i, 1);
  renderImagePreviews();
}

runtimeScope._vlmParseEntry = async function (...args) {
  await _ensureUploadRuntime();
  return runtimeScope._vlmParseEntry?.(...args);
};

async function previewPendingImage(i) {
  await _ensureUploadRuntime();
  return runtimeScope.previewPendingImage?.(i);
}

async function previewPendingPdfText(i) {
  await _ensureUploadRuntime();
  return runtimeScope.previewPendingPdfText?.(i);
}

function openImagePreview(src) {
  if (!src) return;
  if (_uploadLoaded && typeof runtimeScope.openImagePreview === 'function') {
    return runtimeScope.openImagePreview(src);
  }
  void _ensureUploadRuntime().then(() => runtimeScope.openImagePreview?.(src));
}

function openTextPreview(title, meta, text) {
  if (_uploadLoaded && typeof runtimeScope.openTextPreview === 'function') {
    return runtimeScope.openTextPreview(title, meta, text);
  }
  void _ensureUploadRuntime().then(() => runtimeScope.openTextPreview?.(title, meta, text));
}

function closePreview() {
  if (_uploadLoaded && typeof runtimeScope.closePreview === 'function') {
    return runtimeScope.closePreview();
  }
}
