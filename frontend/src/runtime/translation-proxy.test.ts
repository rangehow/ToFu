// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import proxySource from './sections/translation_proxy.js?raw';
import { createComposerSubmissionGate } from '../core/send-startup';
import sendSource from './sections/main/main_send_pipeline.js?raw';

it('translates only committed untranslated human input to English', () => {
  const run = vi.fn(async () => {});
  const translate = new Function('runtimeScope', '_runManualTurnTranslation', 'createComposerSubmissionGate',
    sendSource + '\nreturn _translateAcceptedInput;')({}, run, createComposerSubmissionGate);
  const conv = { id: 'c' };
  const turn = { actor: 'human', turnId: 'u', projection: { content: '你好' } };
  translate(conv, null);
  translate(conv, { ...turn, actor: 'assistant' });
  translate(conv, { ...turn, projection: { content: '你好', translatedContent: 'hello' } });
  translate(conv, turn);
  expect(run).toHaveBeenCalledTimes(1);
  expect(run).toHaveBeenCalledWith(conv, 'u', '你好', 'English');
});

function mountTranslationProxy(env: Record<string, any>) {
  const fn = new Function(
    'runtimeScope',
    'conversations',
    'pushSubscribe',
    '_i18nLang',
    `${proxySource}\nreturn { _uiTranslateTarget, _isAlreadyInTarget, _callTranslateAPI, _runManualTurnTranslation, _resumePendingTranslations };`,
  );
  return fn(
    env.runtimeScope,
    env.conversations ?? [],
    env.pushSubscribe,
    env._i18nLang ?? 'zh',
  );
}

describe('translation_proxy lazy facade', () => {
  it('resolves _uiTranslateTarget synchronously and skips loading for idle conversations', async () => {
    const loader = vi.fn(async () => {});
    const scope: Record<string, any> = {
      _loadTranslationRuntime: loader,
      ConversationTurnRead: { activeAttemptIds: () => [] },
    };
    const proxy = mountTranslationProxy({
      runtimeScope: scope,
      conversations: [{ id: 'c1' }],
      _i18nLang: 'ja',
    });

    expect(proxy._uiTranslateTarget()).toBe('Japanese');
    expect(await proxy._isAlreadyInTarget('hi', 'Japanese')).toBe(false);
    await proxy._resumePendingTranslations('c1');
    expect(loader).not.toHaveBeenCalled();
  });

  it('loads translation runtime on demand for manual translation and first translate push frame', async () => {
    const pushHandlers: Array<(frame: any) => void> = [];
    const runManual = vi.fn(async () => 'done');
    const handleFrame = vi.fn(async () => {});
    const scope: Record<string, any> = {};
    const loader = vi.fn(async () => {
      scope.__translatePushWired = true;
      scope._runManualTurnTranslation = runManual;
      scope._handleTranslatePushFrame = handleFrame;
    });
    scope._loadTranslationRuntime = loader;

    const proxy = mountTranslationProxy({
      runtimeScope: scope,
      conversations: [{ id: 'c2' }],
      pushSubscribe: (_ch: string, _pat: string, cb: (frame: any) => void) => {
        pushHandlers.push(cb);
      },
    });

    // First push frame triggers lazy load and replays itself once
    pushHandlers[0]({ convId: 'c2', turnId: 't1', status: 'running' });
    await new Promise(r => setTimeout(r, 0));
    expect(loader).toHaveBeenCalledTimes(1);
    expect(handleFrame).toHaveBeenCalledTimes(1);

    // Subsequent manual translation reuses loaded runtime without reloading
    await proxy._runManualTurnTranslation({ id: 'c2' }, 't1', 'hello world');
    expect(loader).toHaveBeenCalledTimes(1);
    expect(runManual).toHaveBeenCalledWith({ id: 'c2' }, 't1', 'hello world');
  });
});
