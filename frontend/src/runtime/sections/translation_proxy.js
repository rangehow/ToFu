/* ===== migrated source: translation_proxy.js ===== */
/* Demand-loaded proxy for async conversation translation (`translation-runtime.generated.js`).
 * Keeps idle/non-translated conversations from downloading the 15.6 KiB translation
 * polling and projection adapter on first screen while preserving every sync/async seam. */

const _UILANG_TO_TARGET_PROXY = {
  zh: 'Chinese', 'zh-cn': 'Chinese', 'zh-tw': 'Chinese',
  en: 'English', ja: 'Japanese', ko: 'Korean',
  fr: 'French', de: 'German', es: 'Spanish', ru: 'Russian',
};

function _uiTranslateTarget() {
  const language = (typeof _i18nLang !== 'undefined' && _i18nLang)
    ? String(_i18nLang).toLowerCase() : 'zh';
  return _UILANG_TO_TARGET_PROXY[language] || 'Chinese';
}

let _translationLoadPromise = null;
let _translationLoaded = false;

function _ensureTranslationRuntime() {
  if (_translationLoaded) return Promise.resolve();
  if (!_translationLoadPromise) {
    const loader = runtimeScope._loadTranslationRuntime;
    if (typeof loader !== 'function') {
      return Promise.reject(new Error('Translation runtime loader is unavailable'));
    }
    _translationLoadPromise = Promise.resolve(loader()).then(() => {
      _translationLoaded = true;
    }, (error) => {
      _translationLoadPromise = null;
      throw error;
    });
  }
  return _translationLoadPromise;
}

async function _isAlreadyInTarget(text, targetLanguage) {
  if (!text || typeof text !== 'string' || text.replace(/\s+/g, '').length < 8) return false;
  await _ensureTranslationRuntime();
  return runtimeScope._isAlreadyInTarget(text, targetLanguage);
}

async function _callTranslateAPI(text, targetLang, sourceLang) {
  await _ensureTranslationRuntime();
  return runtimeScope._callTranslateAPI(text, targetLang, sourceLang);
}

async function _runManualTurnTranslation(conv, turnId, sourceText, ...options) {
  if (!conv || !turnId || !String(sourceText || '').trim()) return;
  await _ensureTranslationRuntime();
  return runtimeScope._runManualTurnTranslation(conv, turnId, sourceText, ...options);
}

async function _resumePendingTranslations(convId) {
  const conv = conversations.find((item) => item?.id === convId);
  if (!conv) return;
  const hasActiveAttempts = Boolean(
    runtimeScope.ConversationTurnRead?.activeAttemptIds?.(convId)?.length,
  );
  if (!_translationLoaded && !hasActiveAttempts) return;
  await _ensureTranslationRuntime();
  return runtimeScope._resumePendingTranslations(convId);
}

if (typeof pushSubscribe === 'function') {
  pushSubscribe('translate', '*', (frame) => {
    if (!frame?.convId || !frame.turnId || runtimeScope.__translatePushWired) return;
    void _ensureTranslationRuntime().then(() => {
      return runtimeScope._handleTranslatePushFrame?.(frame);
    }).catch((error) => {
      console.debug('[Translate] lazy push load failed:', error?.message || error);
    });
  });
}
