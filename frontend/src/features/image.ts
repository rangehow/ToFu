/** Demand-loaded owner for unified multimodal generation (image / video / music / speech). */
import '../styles/application/02-image-toolbar.css';
import '../styles/application/02-image-toolbar-model-options.css';
import '../styles/application/02-image-results.css';
import '../styles/application/02-image-batch.css';
import {
  getMediaStudioController,
  type MediaStudioRuntimePorts,
} from './media-studio/composer-bar';
import '../runtime/image-generation-runtime.generated.js';
import { getRuntimeService, resolveRuntimeAction } from '../runtime/app-runtime.js';
import { publishDeliverablePublicPage } from './deliverable-public-share';
import {
  announceFeatureDomainLoaded,
  invokeFeatureEntry,
  type FeatureCallable,
} from '../runtime-bridge';

function resolveCallable<T extends (...args: never[]) => unknown>(name: string): T | undefined {
  const win = window as unknown as Record<string, unknown>;
  const candidate = getRuntimeService(name) ?? resolveRuntimeAction(name) ?? win[name];
  return typeof candidate === 'function' ? (candidate as T) : undefined;
}

function bindStudioController(): void {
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
      const fn = resolveCallable<() => void>('exitImageGenMode');
      fn?.();
    },
    enterCreativeMode: () => {
      const fn = resolveCallable<() => void>('enterImageGenMode');
      const isActive = document.querySelector('.input-box')?.classList.contains('ig-active');
      if (!isActive) fn?.();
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
  controller.mountToolbar(document.getElementById('igModeToolbar'));
}

export async function prepare(): Promise<void> {
  bindStudioController();
  announceFeatureDomainLoaded('image');
}

export async function invoke(name: string, args: readonly unknown[], stub: FeatureCallable): Promise<unknown> {
  bindStudioController();
  return invokeFeatureEntry('image', name, args, stub);
}
