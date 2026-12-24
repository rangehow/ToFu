/**
 * Demand-loaded unified Slide Studio entry point (`/api/v4/slides/*`).
 * Delegates directly to the single interactive Slide Studio controller instead
 * of maintaining a second parallel slide editor.
 */
import { invokeFeatureEntry, type FeatureCallable } from '../runtime-bridge';
import { getRuntimeService } from '../runtime/app-runtime.js';
import { attachLazyEndpoints } from '../api/endpoint-registry/attach';
import { createSlidesEndpoints } from '../api/endpoint-registry/slides';
import { featureRegistry, getFeatureBinding } from '../feature-registry';
import { submitTurnIntent } from '../conversation/application/turn-intent';
import {
  closeSlideStudio,
  openSlideStudio,
  type SlideStudioApi,
} from '../conversation/ui/cinema-director/slide-studio';

attachLazyEndpoints(getRuntimeService('Api'), 'slides', createSlidesEndpoints);

function activeConversationId(): string {
  const active = getFeatureBinding('activeConvId');
  if (typeof active === 'string' && active.trim()) return active.trim();
  const getActiveConv = getFeatureBinding('getActiveConv') as (() => { id?: string } | null) | undefined;
  return String(getActiveConv?.()?.id || '').trim();
}

function slideStudioApi(): SlideStudioApi {
  const apiRoot = getFeatureBinding('Api') as {
    motion?: SlideStudioApi;
    slides?: {
      manifest?: SlideStudioApi['cinemaSlidesManifest'];
      workspacePageHtmlUrl?: SlideStudioApi['cinemaSlidesPageHtmlUrl'];
      patchDeck?: SlideStudioApi['cinemaSlidesPatch'];
      toVideo?: SlideStudioApi['cinemaSlidesToVideo'];
    };
  } | undefined;
  const motion = apiRoot?.motion;
  const slides = apiRoot?.slides;
  return {
    cinemaFileUrl: motion?.cinemaFileUrl
      ?? ((cid, fp) => `/api/v4/motion/cinema/file?conv_id=${encodeURIComponent(cid)}&path=${encodeURIComponent(fp)}`),
    cinemaSlidesManifest: slides?.manifest ?? motion?.cinemaSlidesManifest,
    cinemaSlidesPageHtmlUrl: slides?.workspacePageHtmlUrl ?? motion?.cinemaSlidesPageHtmlUrl,
    cinemaSlidesPatch: slides?.patchDeck ?? motion?.cinemaSlidesPatch,
    cinemaSlidesToVideo: slides?.toVideo ?? motion?.cinemaSlidesToVideo,
  };
}

function openSlidesEditor(deckOrTask: unknown, requestedPage?: unknown, _requestedTotal?: unknown): void {
  const deckPath = String(deckOrTask ?? '').trim();
  const convId = activeConversationId();
  if (!deckPath || !convId) return;
  const initialPage = Math.max(1, Math.trunc(Number(requestedPage) || 1));
  const showToast = getFeatureBinding('showToast') as ((message: string, type?: string) => void) | undefined;
  void openSlideStudio({
    doc: document,
    convId,
    deckPath,
    initialPage,
    api: slideStudioApi(),
    submitIntent: (intent) => submitTurnIntent(convId, intent),
    showToast,
  });
}

function closeSlidesEditor(): void {
  closeSlideStudio(document);
}

Object.assign(featureRegistry, { openSlidesEditor, closeSlidesEditor });

export async function invoke(
  name: string,
  args: readonly unknown[],
  stub: FeatureCallable,
): Promise<unknown> {
  return invokeFeatureEntry('slides-editor', name, args, stub);
}
