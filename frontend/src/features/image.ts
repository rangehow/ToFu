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
import { getRuntimeService, resolveRuntimeAction } from '../runtime/app-runtime.js';
import { publishDeliverablePublicPage } from './deliverable-public-share';
import {
  announceFeatureDomainLoaded,
  invokeFeatureEntry,
  type FeatureCallable,
} from '../runtime-bridge';

function resolveCallable<T extends (...args: never[]) => unknown>(name: string): T | undefined {
  const win = window as unknown as Record<string, unknown>;
  const candidate = getFeatureBinding(name)
    ?? getRuntimeService(name)
    ?? resolveRuntimeAction(name)
    ?? win[name];
  return typeof candidate === 'function' ? (candidate as T) : undefined;
}

let _hooksRegistered = false;

function applyCreativeMode(enabled: boolean): void {
  const applyUi = resolveCallable<(flag: boolean) => void>('_applyImageGenUI');
  applyUi?.(enabled);
  const getActiveConv = resolveCallable<() => Record<string, unknown> | null>('getActiveConv');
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
      const fn = resolveCallable<() => { id?: string } | null>('getActiveConv');
      return fn?.()?.id;
    },
    openSettings: (tab) => {
      const open = resolveCallable<(tabName?: string) => void>('openSettings');
      const switchTab = resolveCallable<(tabName: string) => void>('switchSettingsTab');
      if (open) {
        open(tab);
        if (tab && switchTab) switchTab(tab);
      }
    },
    openLightbox: (src, caption) => {
      const fn = resolveCallable<(url: string, alt?: string) => void>('_openImageFullscreen');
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
        const enter = resolveCallable<() => void>('enterImageGenMode');
        enter?.();
      }
    },
    notify: (message, level) => {
      const toast = resolveCallable<(m: string, t?: string) => void>('showToast');
      if (toast) {
        toast(message, level || 'info');
      } else {
        const log = resolveCallable<(m: string, t?: string) => void>('debugLog');
        log?.(message, level || 'info');
      }
    },
    subscribePush: (channel, taskId, handler) => {
      const subscribe = resolveCallable<
        (ch: string, tid: string, cb: (ev: Record<string, unknown>) => void) => void
      >('pushSubscribe');
      const unsubscribe = resolveCallable<
        (ch: string, tid: string, cb: (ev: Record<string, unknown>) => void) => void
      >('pushUnsubscribe');
      if (!subscribe) return undefined;
      subscribe(channel, taskId, handler);
      return () => {
        unsubscribe?.(channel, taskId, handler);
      };
    },
    sharePublicPage: async (payload) => {
      const openRemoteAccess = resolveCallable<() => void>('openRemoteAccess');
      await publishDeliverablePublicPage(payload, {
        onOpenRemoteAccess: openRemoteAccess,
      });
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
