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
import {
  announceFeatureDomainLoaded,
  invokeFeatureEntry,
  type FeatureCallable,
} from '../runtime-bridge';

function bindStudioController(): void {
  const win = window as unknown as Record<string, unknown>;
  const ports: MediaStudioRuntimePorts = {
    getActiveConversationId: () => {
      const fn = win.getActiveConv as (() => { id?: string } | null) | undefined;
      return fn?.()?.id;
    },
    openSettings: (tab) => {
      const fn = win.openSettings as ((tabName?: string) => void) | undefined;
      fn?.(tab);
    },
    openLightbox: (src, caption) => {
      const fn = win._openImageFullscreen as ((url: string, alt?: string) => void) | undefined;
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
      const fn = win.exitImageGenMode as (() => void) | undefined;
      fn?.();
    },
    enterCreativeMode: () => {
      const fn = win.enterImageGenMode as (() => void) | undefined;
      const isActive = document.querySelector('.input-box')?.classList.contains('ig-active');
      if (!isActive) fn?.();
    },
    notify: (message, level) => {
      const toast = win.showToast as ((m: string, t?: string) => void) | undefined;
      if (toast) {
        toast(message, level || 'info');
      } else {
        const log = win.debugLog as ((m: string, t?: string) => void) | undefined;
        log?.(message, level || 'info');
      }
    },
    subscribePush: (channel, taskId, handler) => {
      const push = win.tofuPush as {
        subscribe?: (ch: string, tid: string, cb: (ev: Record<string, unknown>) => void) => (() => void) | void;
      } | undefined;
      return push?.subscribe?.(channel, taskId, handler);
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
