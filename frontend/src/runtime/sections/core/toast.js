/* ===== migrated source: core/toast.js ===== */
/* ═══════════════════════════════════════════════════════════════════
   core/toast.js — compatibility adapter over the single accessible
   toast authority (`frontend/src/ui/toast.ts`).

   Preserves all legacy `showToast` call forms (simple, UI-kit options,
   4-arg detail, and 5-arg background/async options with convId/convTitle
   click-to-jump-to-conversation) while emitting into the ONE `.ui-toast-region`
   stack so two toast systems never compete or overlap.
   ═══════════════════════════════════════════════════════════════════ */

function _stripEmoji(s) {
  if (!s) return '';
  if (typeof s !== 'string') {
    if (!s || typeof s !== 'object') return String(s);
    const message = typeof s.message === 'string' ? s.message
      : (typeof s.detail === 'string' ? s.detail : '');
    return message ? _stripEmoji(message) : '';
  }
  return String(s)
    .replace(/[\u{1F000}-\u{1FAFF}\u{2600}-\u{27BF}\u{2190}-\u{21FF}\u{2B00}-\u{2BFF}\u{FE0F}\u{2122}\u{2139}\u{2705}\u{2714}\u{2716}\u{274C}\u{2757}\u{26A0}]/gu, '')
    .replace(/^[\s\-–—:·•]+/, '')
    .trim();
}

const _toastTypes = {
  success: { variant: 'success', dur: 3000 },
  error:   { variant: 'error',   dur: 6000 },
  warning: { variant: 'warning', dur: 5000 },
  warn:    { variant: 'warning', dur: 5000 },
  info:    { variant: 'info',    dur: 3500 },
};

/**
 * showToast — flexible API delegated to `ui/toast.ts`:
 *   showToast("消息文本", "success")                 ← simple (message + type)
 *   showToast("消息文本", "info", "detail", 5000)    ← typed with detail
 *   showToast("✅", "Title", "detail", 5000, opts)   ← full (icon, title, detail, ms, opts)
 */
function showToast(iconOrMsg, titleOrType, detail, durationMs, opts) {
  let explicitDuration;
  if (titleOrType && typeof titleOrType === 'object') {
    const variant = titleOrType.variant;
    if (typeof titleOrType.duration === 'number') explicitDuration = titleOrType.duration;
    titleOrType = typeof variant === 'string' && variant in _toastTypes
      ? variant : 'info';
  }

  const isSimple = !titleOrType || (typeof titleOrType === 'string' && titleOrType in _toastTypes);
  let title;
  let type;
  let dur;

  if (isSimple) {
    type = (titleOrType && titleOrType in _toastTypes) ? titleOrType : 'info';
    title = iconOrMsg || '';
    dur = explicitDuration !== undefined
      ? explicitDuration
      : (typeof durationMs === 'number' ? durationMs : _toastTypes[type].dur);
  } else {
    title = titleOrType || '';
    dur = typeof durationMs === 'number' ? durationMs : 4000;
    if (/✅|✓|💡|saved|success/i.test(String(iconOrMsg) + String(title))) type = 'success';
    else if (/❌|✕|fail|error/i.test(String(iconOrMsg) + String(title))) type = 'error';
    else if (/⚠|warn/i.test(String(iconOrMsg) + String(title))) type = 'warning';
    else type = 'info';
  }

  const info = _toastTypes[type] || _toastTypes.info;
  const extra = opts && typeof opts === 'object' ? opts : {};

  const cleanTitle = _stripEmoji(title);
  const cleanDetail = _stripEmoji(detail);
  const _tt = (typeof t === 'function') ? t : null;
  const convId = extra.convId || '';
  const source = extra.convTitle
    ? { label: _tt ? _tt('toast.fromConv') : 'from', title: String(extra.convTitle) }
    : undefined;
  const onClick = typeof extra.onClick === 'function'
    ? extra.onClick
    : (convId && typeof loadConversation === 'function'
      ? () => loadConversation(convId)
      : undefined);

  const uiToast = typeof runtimeScope !== 'undefined' && typeof runtimeScope._uiToast === 'function'
    ? runtimeScope._uiToast
    : null;
  if (uiToast) {
    return uiToast(cleanDetail ? '' : cleanTitle, {
      variant: info.variant,
      title: cleanDetail ? cleanTitle : undefined,
      detail: cleanDetail || undefined,
      hint: extra.hint ? String(extra.hint) : undefined,
      source,
      duration: dur,
      onClick,
    });
  }
  return undefined;
}


/**
 * _ephemeralToast — a minimal "append a styled div to a scoped parent, fade it
 * out after N ms" toast for modal-local install confirmations.
 */
function _ephemeralToast(parent, className, text, ms, replace) {
  if (!parent) return null;
  if (replace !== false) {
    parent.querySelectorAll('.' + className.split(/\s+/)[0]).forEach((n) => n.remove());
  }
  const el = document.createElement('div');
  el.className = className;
  el.textContent = text;
  parent.appendChild(el);
  setTimeout(() => {
    el.style.transition = 'opacity .3s';
    el.style.opacity = '0';
    setTimeout(() => el.remove(), 300);
  }, ms || 3500);
  return el;
}
if (typeof window !== 'undefined') {
  runtimeScope.showToast = showToast;
  runtimeScope._ephemeralToast = _ephemeralToast;
}
