/* ===== migrated source: ui/tool_rounds_rich.js ===== */
/* Retained rich-card composition only. Heavy presenters (checklist-card,
 * timer-card, project-receipt, motion-card) load on demand on the first round
 * of each family, rendering a lightweight shell synchronously and hydrating in
 * place once the chunk resolves. Subsequent renders are synchronous. */
const _lazyCardState = {
  checklist: { mod: null, promise: null },
  timer: { mod: null, promise: null },
  project: { mod: null, promise: null },
  motion: { mod: null, promise: null },
};
let _lazyCardSeq = 0;
const _lazyCardPending = new Map();

function _hydrateLazyToolCards(kind, mod) {
  if (typeof document === 'undefined') {
    for (const [id, entry] of _lazyCardPending) {
      if (entry.kind === kind) _lazyCardPending.delete(id);
    }
    return;
  }
  const nodes = document.querySelectorAll(`[data-lazy-tool-kind="${kind}"]`);
  for (const el of nodes) {
    const id = el.getAttribute('data-lazy-tool-card');
    const entry = id ? _lazyCardPending.get(id) : null;
    if (!entry) continue;
    _lazyCardPending.delete(id);
    const html = entry.render(mod);
    if (!html) continue;
    const blockHost = el.closest('.conversation-block');
    const tpl = document.createElement('template');
    tpl.innerHTML = html;
    el.replaceWith(tpl.content);
    if (blockHost && '_tofuRenderedHtml' in blockHost) {
      delete blockHost._tofuRenderedHtml;
    }
  }
  for (const [id, entry] of _lazyCardPending) {
    if (entry.kind === kind) _lazyCardPending.delete(id);
  }
  if (kind === 'motion' && document.querySelector('.ptool-work-card') && typeof _wuScanSoon === 'function') {
    _wuScanSoon();
  }
}

function _ensureLazyCard(kind, loader) {
  const slot = _lazyCardState[kind];
  if (slot.mod) return Promise.resolve(slot.mod);
  if (!slot.promise) {
    const pending = Promise.resolve(loader()).then((mod) => {
      slot.mod = mod;
      _hydrateLazyToolCards(kind, mod);
      return mod;
    }).catch((error) => {
      if (slot.promise === pending) slot.promise = null;
      throw error;
    });
    slot.promise = pending;
  }
  return slot.promise;
}

function _renderLazyToolCardShell(kind, shellClass, svg, label, badgeHtml, loader, render) {
  const slot = _lazyCardState[kind];
  if (slot.mod) return render(slot.mod);
  const id = String(++_lazyCardSeq);
  _lazyCardPending.set(id, { kind, render });
  void _ensureLazyCard(kind, loader).catch(() => undefined);
  return `<div class="${shellClass}" data-lazy-tool-card="${id}" data-lazy-tool-kind="${kind}"><div class="ptool-line">${svg || ''}<span class="ptool-text">${escapeHtml(label || '')}</span>${badgeHtml || ''}</div></div>`;
}

const _checklistCardText = (key, fallback) => typeof t === 'function' ? t(key, fallback) : fallback;
function _renderTodoBlock(round, svg, q, badgeHtml) {
  return _renderLazyToolCardShell(
    'checklist',
    'ptool-todo-block',
    svg,
    q || round?.toolName || 'Checklist',
    badgeHtml,
    loadChecklistCardModule,
    (mod) => mod.renderChecklistCard(round, svg, () => _rowRightControls(round), _checklistCardText),
  );
}

const _timerCardPorts = Object.freeze({
  text: (key, fallback) => typeof t === 'function' ? t(key, fallback) : fallback,
  now: () => Date.now(),
  icon: (name, size) => Icon(name, size),
  markdown: content => typeof renderMarkdown === 'function' ? renderMarkdown(content) : escapeHtml(content),
  toolIcon: name => typeof _TOOL_DISPLAY !== 'undefined' ? _TOOL_DISPLAY[name]?.icon : undefined,
  formatTime: timestamp => new Date(timestamp).toLocaleTimeString(),
  demandCountdown: () => { if (typeof _demandToolElapsedTicker === 'function') _demandToolElapsedTicker(); },
});
function _renderTimerWatcherBlock(round, svg) {
  return _renderLazyToolCardShell(
    'timer',
    'ptool-timer-block',
    svg,
    round?.query || round?.toolName || 'Timer',
    '',
    loadTimerCardModule,
    (mod) => mod.renderTimerCard(round, _timerRecoveryPresentation(round), _rowRightControls(round), _timerCardPorts),
  );
}
function _tickTimerCountdowns() {
  const mod = _lazyCardState.timer.mod;
  return mod ? mod.refreshTimerCountdowns(document, _timerCardPorts) : false;
}
function _timerWatcherToggle(el, ev) {
  const mod = _lazyCardState.timer.mod;
  if (mod) { mod.toggleTimerWatcher(el, ev, _timerCardPorts.demandCountdown); return; }
  void _ensureLazyCard('timer', loadTimerCardModule).then(m => m.toggleTimerWatcher(el, ev, _timerCardPorts.demandCountdown)).catch(() => undefined);
}
function _timerInstructionToggle(el, ev) {
  const mod = _lazyCardState.timer.mod;
  if (mod) { mod.toggleTimerInstruction(el, ev); return; }
  void _ensureLazyCard('timer', loadTimerCardModule).then(m => m.toggleTimerInstruction(el, ev)).catch(() => undefined);
}
function _timerPollToggle(el, ev) {
  const mod = _lazyCardState.timer.mod;
  if (mod) { mod.toggleTimerPoll(el, ev); return; }
  void _ensureLazyCard('timer', loadTimerCardModule).then(m => m.toggleTimerPoll(el, ev)).catch(() => undefined);
}

/* Project receipt presentation is owned by typed modules. Delete this bridge
 * with core dispatch migration; it owns no metadata, state or lifecycle. */
const _projectReceiptPorts = Object.freeze({
  text: (key, fallback) => typeof t === 'function' ? t(key, fallback) : fallback,
  markdown: content => renderMarkdown(content),
  icon: (name, size) => typeof Icon === 'function' ? Icon(name, size) : undefined,
  inlineMarkup: content => typeof _tpInlineMd === 'function' ? _tpInlineMd(content) : undefined,
  conversationTitle: id => typeof convTitleById === 'function' ? convTitleById(id) : undefined,
  now: () => Date.now(),
});
function _renderConvMetaBlock(round, svg, q, badgeHtml) {
  return _renderLazyToolCardShell(
    'project',
    'ptool-conv-meta-block',
    svg,
    q || round?.toolName || '',
    badgeHtml,
    loadProjectReceiptModule,
    (mod) => mod.renderProjectReceipt(round, svg, badgeHtml, _projectReceiptPorts),
  );
}

/* Multimedia receipts live in typed motion-card owners; remove this bridge
 * when core dispatch moves to the typed conversation renderer. */
const _motionCardPorts = Object.freeze({
  text: (key, fallback) => typeof t === 'function' ? t(key, fallback) : fallback,
  scanWorkUnits: () => { if (typeof _wuScanSoon === 'function') _wuScanSoon(); },
  convId: () => (typeof runtimeScope.activeConvId === 'string' ? runtimeScope.activeConvId : ''),
  resolveCinemaFileUrl: (convId, filePath) => (
    typeof Api !== 'undefined' && Api?.motion?.cinemaFileUrl
      ? Api.motion.cinemaFileUrl(convId, filePath)
      : `/api/v4/motion/cinema/file?conv_id=${encodeURIComponent(convId)}&path=${encodeURIComponent(filePath)}`
  ),
});
function _renderMotionVideoBlock(round, svg, q, badgeHtml) {
  const tn = round?.toolName || '';
  if (tn.startsWith('cinema_') || tn.startsWith('slides_') || tn.startsWith('motion_video_')
      || tn.startsWith('produce_') || tn === 'generate_image' || tn === 'generate_video'
      || tn === 'generate_music' || tn === 'generate_audio_stem' || tn === 'generate_speech'
      || tn === 'inspect_image' || tn === 'inspect_video'
      || tn === 'patch_slides' || tn === 'restyle_slides' || tn === 'edit_slides' || tn === 'revert_slides') {
    runtimeScope.cinemaDirectorController?.scheduleRefresh?.();
  }
  return _renderLazyToolCardShell(
    'motion',
    'ptool-motion-block',
    svg,
    q || tn || 'Media',
    badgeHtml,
    loadMotionCardModule,
    (mod) => mod.renderMotionCard(round, svg, badgeHtml, _motionCardPorts),
  );
}
