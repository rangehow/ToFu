/** Demand-loaded owner for unified multimodal generation (image / video / music / speech). */
import '../styles/application/02-image-toolbar.css';
import '../styles/application/02-image-toolbar-model-options.css';
import '../styles/application/02-image-results.css';
import '../styles/application/02-image-batch.css';
import {
  getMediaStudioController,
  type MediaStudioRuntimePorts,
} from './media-studio/composer-bar';
import {
  featureRegistry,
  getFeatureBinding,
  readLiveRuntimeBinding,
} from '../feature-registry';
import {
  announceFeatureDomainLoaded,
  invokeFeatureEntry,
  type FeatureCallable,
} from '../runtime-bridge';

type PushSubscribeFn = (channel: string, taskId: string, cb: (ev: Record<string, unknown>) => void) => void;
type PushUnsubscribeFn = (channel: string, taskId: string, cb?: (ev: Record<string, unknown>) => void) => void;

let _hooksRegistered = false;

function applyCreativeMode(enabled: boolean): void {
  const applyUi = getFeatureBinding('_applyImageGenUI') as ((flag: boolean) => void) | undefined;
  applyUi?.(enabled);
  const getActiveConv = getFeatureBinding('getActiveConv') as (() => Record<string, unknown> | null) | undefined;
  const conv = getActiveConv?.();
  if (conv) conv.imageGenMode = enabled;
}

function registerLegacyMediaHooks(controller: ReturnType<typeof getMediaStudioController>): void {
  if (_hooksRegistered) return;
  _hooksRegistered = true;

  const enterImageGenMode = (): void => {
    const currentlyActive = Boolean(readLiveRuntimeBinding('imageGenMode'))
      || Boolean(document.querySelector('.input-box')?.classList.contains('ig-active'));
    if (currentlyActive) {
      exitImageGenMode();
      return;
    }
    applyCreativeMode(true);
    controller.mountToolbar(document.getElementById('igModeToolbar'));
    if (!controller.getState().catalog && !controller.getState().loadingCatalog) {
      void controller.refreshCapabilities();
    }
  };

  const exitImageGenMode = (): void => {
    applyCreativeMode(false);
  };

  const generateImageDirect = async (): Promise<void> => {
    const input = document.getElementById('userInput') as HTMLTextAreaElement | null;
    const prompt = input?.value?.trim() || '';
    if (!prompt) return;
    if (!controller.getState().catalog && !controller.getState().loadingCatalog) {
      await controller.refreshCapabilities();
    }
    const job = await controller.submitFromPrompt(prompt);
    if (job && input) {
      input.value = '';
      input.dispatchEvent(new Event('input', { bubbles: true }));
    }
  };

  const _igCancelGeneration = (): void => {
    void controller.cancelActiveJobs();
  };

  const _igRetryGenerationTurn = async (
    conv: { id?: string } | null | undefined,
    turnId: string,
  ): Promise<void> => {
    const convId = String(conv?.id || '').trim();
    if (!convId || !turnId) return;
    const store = getFeatureBinding('ConversationTurnStore') as {
      readRuntimeState?: (id: string) => {
        turnsById?: Record<string, { projection?: { content?: string; imageGeneration?: { prompt?: string } } }>;
      } | null;
    } | undefined;
    const turn = store?.readRuntimeState?.(convId)?.turnsById?.[turnId];
    const prompt = String(
      turn?.projection?.imageGeneration?.prompt
      || turn?.projection?.content
      || '',
    ).trim();
    if (!prompt) return;
    if (!controller.getState().catalog && !controller.getState().loadingCatalog) {
      await controller.refreshCapabilities();
    }
    await controller.submitFromPrompt(prompt);
  };

  const _loadIgModels = async (): Promise<void> => {
    await controller.refreshCapabilities();
  };

  Object.assign(featureRegistry, {
    enterImageGenMode,
    exitImageGenMode,
    generateImageDirect,
    _igCancelGeneration,
    _igRetryGenerationTurn,
    _loadIgModels,
  });
}

function bindStudioController(): ReturnType<typeof getMediaStudioController> {
  const win = window as unknown as Record<string, unknown>;
  const ports: MediaStudioRuntimePorts = {
    getActiveConversationId: () => {
      const fn = getFeatureBinding('getActiveConv') as (() => { id?: string } | null) | undefined;
      return fn?.()?.id;
    },
    openSettings: (tab) => {
      const fn = getFeatureBinding('openSettings') as ((tabName?: string) => void) | undefined;
      fn?.(tab);
    },
    openLightbox: (src, caption) => {
      const fn = getFeatureBinding('_openImageFullscreen') as ((url: string, alt?: string) => void) | undefined;
      if (fn) {
        fn(src, caption);
      } else {
        getMediaStudioController().openImageLightbox(src, caption);
      }
    },
    focusPromptInput: (text) => {
      const input = document.getElementById('userInput') as HTMLTextAreaElement | null;
      if (!input) return;
      if (typeof text === 'string') {
        input.value = text;
        input.dispatchEvent(new Event('input', { bubbles: true }));
      }
      input.focus();
    },
    exitCreativeMode: () => {
      applyCreativeMode(false);
    },
    enterCreativeMode: () => {
      const isActive = document.querySelector('.input-box')?.classList.contains('ig-active');
      if (!isActive) {
        const enter = getFeatureBinding('enterImageGenMode') as (() => void) | undefined;
        enter?.();
      }
    },
    notify: (message, level) => {
      const toast = getFeatureBinding('showToast') as ((m: string, t?: string) => void) | undefined;
      if (toast) {
        toast(message, level || 'info');
      } else {
        const log = getFeatureBinding('debugLog') as ((m: string, t?: string) => void) | undefined;
        log?.(message, level || 'info');
      }
    },
    subscribePush: (channel, taskId, handler) => {
      const sub = getFeatureBinding('pushSubscribe') as PushSubscribeFn | undefined;
      const unsub = getFeatureBinding('pushUnsubscribe') as PushUnsubscribeFn | undefined;
      if (typeof sub !== 'function') return undefined;
      sub(channel, taskId, handler);
      return () => {
        if (typeof unsub === 'function') unsub(channel, taskId, handler);
      };
    },
  };
  const controller = getMediaStudioController(ports);
  win.__TOFU_MEDIA_STUDIO__ = controller;
  registerLegacyMediaHooks(controller);
  controller.mountToolbar(document.getElementById('igModeToolbar'));
  return controller;
}

export async function prepare(): Promise<void> {
  bindStudioController();
  announceFeatureDomainLoaded('image');
}

export async function invoke(name: string, args: readonly unknown[], stub: FeatureCallable): Promise<unknown> {
  bindStudioController();
  return invokeFeatureEntry('image', name, args, stub);
}
