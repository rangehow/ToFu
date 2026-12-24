// @ts-check
/* Generated lazy retained runtime: translation. Do not edit directly. */
import { featureRegistry as runtimeScope } from '../feature-registry';
import { _i18nLang } from '../i18n/index';

const Api = runtimeScope.Api;
if (!Api || typeof Api !== 'object') throw new Error('translation runtime dependency is unavailable: Api');
const errorEnvelopeMessage = runtimeScope.errorEnvelopeMessage;
if (typeof errorEnvelopeMessage !== 'function') throw new Error('translation runtime dependency is unavailable: errorEnvelopeMessage');
const showToast = runtimeScope.showToast;
if (typeof showToast !== 'function') throw new Error('translation runtime dependency is unavailable: showToast');
const pushSubscribe = runtimeScope.pushSubscribe;
if (typeof pushSubscribe !== 'function') throw new Error('translation runtime dependency is unavailable: pushSubscribe');
const pushOnReconnect = runtimeScope.pushOnReconnect;
if (typeof pushOnReconnect !== 'function') throw new Error('translation runtime dependency is unavailable: pushOnReconnect');
const composerTranslationStatus = runtimeScope.composerTranslationStatus;
if (!composerTranslationStatus || typeof composerTranslationStatus !== 'object') throw new Error('translation runtime dependency is unavailable: composerTranslationStatus');
const TRANSLATION_CLAIMS = runtimeScope.TRANSLATION_CLAIMS;
if (!TRANSLATION_CLAIMS || typeof TRANSLATION_CLAIMS !== 'object') throw new Error('translation runtime dependency is unavailable: TRANSLATION_CLAIMS');
const conversations = runtimeScope.conversations;
if (!conversations || typeof conversations !== 'object') throw new Error('translation runtime dependency is unavailable: conversations');
const activeConvId = runtimeScope.activeConvId;
if (activeConvId === undefined) throw new Error('translation runtime dependency is unavailable: activeConvId');
/* ===== migrated source: translation.js ===== */
/* Async translation application adapter.
 *
 * The translation worker commits completed/skipped facts to the backend Turn
 * with CAS. This module owns only task initiation, polling and lifecycle-local
 * presentation; it never mutates a projected message or TurnStore document.
 */

const _TRANSLATE_FALLBACK_DELAY = 2500;
const _translationTasksByTurn = new Map();
const _translationWaitersByTask = new Map();

const _UILANG_TO_TARGET = {
  zh: 'Chinese', 'zh-cn': 'Chinese', 'zh-tw': 'Chinese',
  en: 'English', ja: 'Japanese', ko: 'Korean',
  fr: 'French', de: 'German', es: 'Spanish', ru: 'Russian',
};
const _TARGET_TO_CODE = {
  Chinese: 'zh', English: 'en', Japanese: 'ja', Korean: 'ko',
  French: 'fr', German: 'de', Spanish: 'es', Russian: 'ru',
};

function _translationTaskKey(convId, turnId) {
  return String(convId || '') + ':' + String(turnId || '');
}

function _uiTranslateTarget() {
  const language = (typeof _i18nLang !== 'undefined' && _i18nLang)
    ? String(_i18nLang).toLowerCase() : 'zh';
  return _UILANG_TO_TARGET[language] || 'Chinese';
}

async function _isAlreadyChinese(text) {
  if (!text || typeof text !== 'string' || text.replace(/\s+/g, '').length < 8) {
    return false;
  }
  const result = await Api.text.detectLanguage(text);
  return Boolean(result?.is_chinese);
}

async function _isAlreadyInTarget(text, targetLanguage) {
  if (!text || typeof text !== 'string' || text.replace(/\s+/g, '').length < 8) {
    return false;
  }
  const expected = _TARGET_TO_CODE[targetLanguage];
  if (!expected) return false;
  const result = await Api.text.detectLanguage(text, { forceFasttext: true });
  return result?.detected?.code === expected;
}

/* Retained generic (non-conversation) translation client used by project and
 * stream helpers. It returns text and owns no conversation state. */
async function _callTranslateAPI(text, targetLang, sourceLang) {
  const result = await Api.translate.run({ text, targetLang, sourceLang });
  if (!result?._ok) {
    const detail = (typeof errorEnvelopeMessage === 'function'
      ? errorEnvelopeMessage(result?.error) : '')
      || (typeof result?.error === 'string' ? result.error : '')
      || 'Translation failed';
    throw new Error(detail);
  }
  return result.translated;
}

function _translationTurn(convId, turnId) {
  return runtimeScope.ConversationTurnStore?.readRuntimeState?.(convId)
    ?.turnsById?.[turnId] || null;
}

function _setTranslationActivity(convId, turnId, activity) {
  runtimeScope.ConversationSurfacePresentation?.setTranslationActivity?.(
    convId, turnId, activity || null,
  );
}

async function _runManualTurnTranslation(conv, turnId, sourceText, targetLanguage) {
  if (!conv || !turnId || !String(sourceText || '').trim()) return;
  _setTranslationActivity(conv.id, turnId, {
    status: 'pending', message: 'Translating…',
  });
  try {
    const alreadyChinese = !targetLanguage && await _isAlreadyChinese(sourceText);
    await _runTranslationPipeline(conv, turnId, {
      sourceLang: '',
      targetLang: targetLanguage || (alreadyChinese ? 'English' : 'Chinese'),
      field: 'translatedContent',
      skipTargetProbe: true,
    });
  } catch (error) {
    const messageText = error?.message || 'Translation failed';
    _setTranslationActivity(conv.id, turnId, {
      status: 'failed', message: messageText, error: messageText,
    });
    if (typeof showToast === 'function') showToast(messageText, 'error');
  }
}

function _translationErrorText(result) {
  return (typeof errorEnvelopeMessage === 'function'
    ? errorEnvelopeMessage(result?.error) : '')
    || (typeof result?.error === 'string' ? result.error : '')
    || 'Translation failed';
}

function _translationPendingActivity(frame) {
  const partial = typeof frame?.partial === 'string' ? frame.partial : undefined;
  const partialByRound = frame?.partialByRound
      && typeof frame.partialByRound === 'object'
    ? frame.partialByRound : undefined;
  return {
    status: 'pending',
    message: frame?.statusMessage || 'Translating…',
    ...(partial !== undefined ? { partial } : {}),
    ...(partialByRound !== undefined ? { partialByRound } : {}),
  };
}

async function _hydrateTranslatedTurn(conv) {
  if (!conv) return;
  await runtimeScope.ConversationTurnStore?.hydrateConversation?.(conv);
}

async function _startTranslateTask(
  text, targetLang, sourceLang, convId, turnId, field, msgId,
) {
  if (convId && !turnId) {
    throw new Error(
      'Message is not attached to an authoritative turn; reload and retry.',
    );
  }
  const result = await Api.translate.start({
    text, targetLang, sourceLang, convId, turnId, field,
    ...(msgId ? { msgId } : {}),
  });
  if (!result?.taskId) throw new Error('Translation task did not start');
  return result.taskId;
}

async function _pollTranslateTask(taskId) {
  return Api.translate.poll(taskId);
}

async function _pollTranslateTaskBatch(taskIds) {
  if (!taskIds.length) return [];
  const results = await Api.translate.pollBatch(taskIds);
  return Array.isArray(results) ? results : [];
}

async function _settleTranslationTask(conv, turnId, taskId, result) {
  const key = _translationTaskKey(conv.id, turnId);
  const current = _translationTasksByTurn.get(key);
  if (current?.taskId && current.taskId !== taskId) return false;
  _translationTasksByTurn.delete(key);
  const resolveWaiter = _translationWaitersByTask.get(taskId);
  if (resolveWaiter) {
    _translationWaitersByTask.delete(taskId);
    resolveWaiter.done?.();
  }
  if (result?.status === 'done' || result?.noop === true) {

    if (current?.translationWait) composerTranslationStatus.finish(
      current.translationWait, 'completed', result?.model);
    _setTranslationActivity(conv.id, turnId, null);
    await _hydrateTranslatedTurn(conv);
    return true;
  }
  if (current?.translationWait) composerTranslationStatus.finish(
    current.translationWait, result?.status === 'aborted' ? 'cancelled' : 'failed');
  const error = _translationErrorText(result);
  _setTranslationActivity(conv.id, turnId, {
    status: 'failed', message: error, error,
  });
  if (typeof showToast === 'function') showToast(error, 'error');
  return false;
}

function _translationPushConnected() {
  const fn = typeof runtimeScope !== 'undefined' ? runtimeScope.pushIsConnected : undefined;
  return typeof fn === 'function' && fn() === true;
}

async function _waitForTranslationSettlement({
  conv, turnId, taskId,
}) {
  const taskKey = _translationTaskKey(conv.id, turnId);
  const checkOnce = async () => {
    if (_translationTasksByTurn.get(taskKey)?.taskId !== taskId) return true;
    const result = await _pollTranslateTask(taskId);
    if (_translationTasksByTurn.get(taskKey)?.taskId !== taskId) return true;
    if (result?.status === 'running') {
      _setTranslationActivity(
        conv.id, turnId, _translationPendingActivity(result),
      );
      return false;
    }
    if (result?.status === 'not_found') {
      try { await _hydrateTranslatedTurn(conv); }
      catch (_ignored) { /* terminal presentation below remains actionable */ }
    }
    await _settleTranslationTask(conv, turnId, taskId, result);
    return true;
  };

  /* Push-first: when PushHub is open, `_handleTranslatePushFrame` (channel
   * `translate`) + Conversation Sync v3 SSE deliver live progress and terminal
   * settlement with zero periodic polling. Reconnect triggers one single
   * reconciliation read; only a disconnected socket uses bounded fallback. */
  while (_translationTasksByTurn.get(taskKey)?.taskId === taskId) {
    let wakeResolve = null;
    let fallbackTimer = null;
    const cancelFallback = () => {
      if (fallbackTimer != null) {
        clearTimeout(fallbackTimer);
        fallbackTimer = null;
      }
    };
    const armFallback = () => {
      if (!wakeResolve || fallbackTimer != null) return;
      const expected = wakeResolve;
      fallbackTimer = setTimeout(() => {
        fallbackTimer = null;
        if (wakeResolve === expected) {
          wakeResolve = null;
          expected();
        }
      }, _TRANSLATE_FALLBACK_DELAY);
    };
    const wake = () => {
      cancelFallback();
      if (wakeResolve) {
        const fn = wakeResolve;
        wakeResolve = null;
        fn();
      }
    };
    const waiter = {
      done: wake,
      reconcile: wake,
      onStatusChange(connected) {
        if (!connected) armFallback();
        else cancelFallback();
      },
    };
    _translationWaitersByTask.set(taskId, waiter);
    try {
      await new Promise((resolve) => {
        wakeResolve = resolve;
        if (!_translationPushConnected()) {
          armFallback();
        }
      });
    } finally {
      cancelFallback();
      if (_translationWaitersByTask.get(taskId) === waiter) {
        _translationWaitersByTask.delete(taskId);
      }
    }
    if (_translationTasksByTurn.get(taskKey)?.taskId !== taskId) return;
    if (await checkOnce()) return;
  }
}

function _pollTranslationUntilSettled(options) {
  const taskId = options?.taskId;
  const existing = _translationWaitersByTask.get(taskId)?.promise;
  if (existing) return existing;
  const promise = _waitForTranslationSettlement(options);
  const entry = _translationWaitersByTask.get(taskId);
  if (entry) entry.promise = promise;
  return promise;
}

async function _markTranslationSkipped(conv, turn, targetLanguage) {
  const projection = {
    ...turn.projection,
    translation: {
      status: 'skipped',
      skippedReason: 'already_target_language',
      targetLanguage,
    },
  };
  await runtimeScope.ConversationTurnStore.updateConversationTurn(
    conv, turn.turnId, projection,
  );
}

async function _runTranslationPipeline(conv, turnId, options) {
  if (!conv) return;
  const turn = typeof turnId === 'string'
    ? _translationTurn(conv.id, turnId) : null;
  if (!turn) {
    const error = 'Message is not attached to an authoritative turn; reload and retry.';
    _setTranslationActivity(conv.id, turnId, null);
    if (typeof showToast === 'function') showToast(error, 'error');
    return;
  }
  const field = options?.field || 'translatedContent';
  const sourceText = options?.text != null
    ? String(options.text) : String(turn.projection.content || '');
  if (!sourceText.trim()) return;
  const targetLanguage = options?.targetLang || _uiTranslateTarget();
  const sourceLanguage = options?.sourceLang || '';
  const key = _translationTaskKey(conv.id, turnId);

  if (!options?.existingTaskId && !options?.skipTargetProbe
      && await _isAlreadyInTarget(sourceText, targetLanguage)) {
    try {
      await _markTranslationSkipped(conv, turn, targetLanguage);
      _setTranslationActivity(conv.id, turnId, null);
    } catch (error) {
      _setTranslationActivity(conv.id, turnId, {
        status: 'failed', message: error?.message || 'Translation failed',
        error: error?.message || error,
      });
    }
    return;
  }

  if (!options?.existingTaskId
      && !TRANSLATION_CLAIMS.claim(conv.id, turnId)) return;


  const translationWait = composerTranslationStatus.begin(conv.id, 'turn');

  try {
    const taskId = options?.existingTaskId || await _startTranslateTask(
      sourceText,
      targetLanguage,
      sourceLanguage,
      conv.id,
      turnId,
      field,
      '',
    );
    _translationTasksByTurn.set(key, {
      taskId, field, sourceLang: sourceLanguage, targetLang: targetLanguage,
      translationWait,
    });
    _setTranslationActivity(conv.id, turnId, {
      status: 'pending', message: 'Translating…',
    });
    await _pollTranslationUntilSettled({
      conv, turnId, taskId, field,
      sourceLang: sourceLanguage, targetLang: targetLanguage,
    });

  } catch (error) {
    _translationTasksByTurn.delete(key);
    const messageText = error?.message || 'Translation failed';
    _setTranslationActivity(conv.id, turnId, {
      status: 'failed', message: messageText, error: messageText,
    });
    if (typeof showToast === 'function') showToast(messageText, 'error');
  } finally {
    TRANSLATION_CLAIMS.release(conv.id, turnId);

    composerTranslationStatus.finish(translationWait, 'failed');
  }
}

/* Running-turn previews are pushed once per block and stay task-local until
 * the Turn settles, so a reload, a reconnect or frames that arrived while the
 * page showed something else would leave already translated blocks in the
 * source language until the turn ends. Re-read the completed previews of
 * running turns; later push frames keep extending the same index. */
const _previewRehydrateInFlight = new Map();
function _rehydrateRunningTurnPreviews(convId) {
  if (!runtimeScope.ConversationTurnRead?.activeAttemptIds?.(convId)?.length) {
    return Promise.resolve();
  }
  const existing = _previewRehydrateInFlight.get(convId);
  if (existing) return existing;
  const promise = (async () => {
    try {
      const previews = await Api.translate.previews(convId);
      for (const preview of Array.isArray(previews) ? previews : []) {
        if (preview?.turnId) {
          _setTranslationActivity(
            convId, preview.turnId, _translationPendingActivity(preview),
          );
        }
      }
    } catch (error) {
      console.debug(
        '[Translate] preview rehydration failed:', error?.message || error,
      );
    } finally {
      if (_previewRehydrateInFlight.get(convId) === promise) {
        _previewRehydrateInFlight.delete(convId);
      }
    }
  })();
  _previewRehydrateInFlight.set(convId, promise);
  return promise;
}

/* Page/tab activation resumes tasks initiated in this browser lifetime and
 * re-reads live previews of running turns. Durable results converge
 * independently through Conversation Sync v3. */
function _translationConversations() {
  if (typeof runtimeScope !== 'undefined' && Array.isArray(runtimeScope.conversations)) {
    return runtimeScope.conversations;
  }
  return (typeof conversations !== 'undefined' && Array.isArray(conversations)) ? conversations : [];
}

function _translationActiveConvId() {
  if (typeof runtimeScope !== 'undefined' && runtimeScope.activeConvId !== undefined) {
    return runtimeScope.activeConvId;
  }
  return (typeof activeConvId !== 'undefined') ? activeConvId : null;
}

async function _resumePendingTranslations(convId) {
  const conv = _translationConversations().find((item) => item?.id === convId);
  if (!conv) return;
  const previews = _rehydrateRunningTurnPreviews(convId);
  const pending = [..._translationTasksByTurn.entries()]
    .filter(([key]) => key.startsWith(String(convId) + ':'));
  if (!pending.length) {
    await previews;
    return;
  }
  const results = await _pollTranslateTaskBatch(
    pending.map(([, task]) => task.taskId),
  );
  const byTask = new Map(results.map((result) => [result.taskId, result]));
  for (const [key, task] of pending) {
    const turnId = key.slice(String(convId).length + 1);
    const result = byTask.get(task.taskId);
    if (result?.status === 'running') {
      _setTranslationActivity(
        convId, turnId, _translationPendingActivity(result),
      );
      void _pollTranslationUntilSettled({
        conv, turnId, taskId: task.taskId, field: task.field,
        sourceLang: task.sourceLang, targetLang: task.targetLang,
      });
    } else {
      await _settleTranslationTask(
        conv, turnId, task.taskId,
        result || { status: 'not_found', error: 'Translation task expired' },
      );
    }
  }
  await previews;
}

async function _handleTranslatePushFrame(frame) {
  try {
    if (!frame?.convId || !frame.turnId) return;
    const conv = _translationConversations().find((item) => item?.id === frame.convId);
    if (!conv) return;
    if (frame.status === 'running' || frame.type === 'running') {

      _setTranslationActivity(
        frame.convId, frame.turnId, _translationPendingActivity(frame),
      );
      return;
    }
    const currentTask = _translationTasksByTurn.get(
      _translationTaskKey(frame.convId, frame.turnId));
    if (currentTask?.taskId && frame.taskId && currentTask.taskId !== frame.taskId) return;
    if (frame.status === 'done' || frame.type === 'done'
        || frame.noop === true) {

      if (currentTask?.translationWait) composerTranslationStatus.finish(
        currentTask.translationWait, 'completed', frame.model);
      _setTranslationActivity(frame.convId, frame.turnId, null);
      _translationTasksByTurn.delete(
        _translationTaskKey(frame.convId, frame.turnId),
      );
      if (currentTask?.taskId) _translationWaitersByTask.get(currentTask.taskId)?.done?.();
      await _hydrateTranslatedTurn(conv);
      return;
    }
    if (frame.status === 'error' || frame.type === 'error') {

      if (currentTask?.translationWait) composerTranslationStatus.finish(
        currentTask.translationWait, 'failed');
      _translationTasksByTurn.delete(
        _translationTaskKey(frame.convId, frame.turnId),
      );
      if (currentTask?.taskId) _translationWaitersByTask.get(currentTask.taskId)?.done?.();
      const error = _translationErrorText(frame);
      _setTranslationActivity(frame.convId, frame.turnId, {
        status: 'failed', message: error, error,
      });
      return;
    }
    if (frame.status === 'aborted' || frame.type === 'aborted') {

      if (currentTask?.translationWait) composerTranslationStatus.finish(
        currentTask.translationWait, 'cancelled');
      _translationTasksByTurn.delete(
        _translationTaskKey(frame.convId, frame.turnId),
      );
      if (currentTask?.taskId) _translationWaitersByTask.get(currentTask.taskId)?.done?.();
      _setTranslationActivity(frame.convId, frame.turnId, null);
    }
  } catch (error) {
    console.debug(
      '[Translate] authority adoption failed:', error?.message || error,
    );
  }
}

(function wireServerTranslationProjection() {
  if (typeof pushSubscribe !== 'function'
      || runtimeScope.__translatePushWired) return;
  runtimeScope.__translatePushWired = true;
  pushSubscribe('translate', '*', _handleTranslatePushFrame);
  if (typeof pushOnReconnect === 'function') {
    // Frames published while the socket was down are not replayed: trigger one
    // reconciliation check for active translation tasks and running previews.
    pushOnReconnect(() => {
      for (const waiter of _translationWaitersByTask.values()) {
        waiter?.reconcile?.();
      }
      const currentId = _translationActiveConvId();
      if (currentId) {
        void _rehydrateRunningTurnPreviews(currentId);
      }
    });
  }
  const onStatusChange = runtimeScope.pushOnStatusChange;
  if (typeof onStatusChange === 'function') {
    onStatusChange((connected) => {
      for (const waiter of _translationWaitersByTask.values()) {
        waiter?.onStatusChange?.(connected);
      }
    });
  }
})();

// BEGIN GENERATED LAZY RUNTIME PORTS — translation
runtimeScope._uiTranslateTarget = _uiTranslateTarget;
runtimeScope._isAlreadyChinese = _isAlreadyChinese;
runtimeScope._isAlreadyInTarget = _isAlreadyInTarget;
runtimeScope._callTranslateAPI = _callTranslateAPI;
runtimeScope._runManualTurnTranslation = _runManualTurnTranslation;
runtimeScope._runTranslationPipeline = _runTranslationPipeline;
runtimeScope._resumePendingTranslations = _resumePendingTranslations;
runtimeScope._handleTranslatePushFrame = _handleTranslatePushFrame;
// END GENERATED LAZY RUNTIME PORTS
// BEGIN GENERATED LAZY RUNTIME ACTIONS — translation
// END GENERATED LAZY RUNTIME ACTIONS
