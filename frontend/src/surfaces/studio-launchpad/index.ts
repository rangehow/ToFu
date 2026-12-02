/**
 * Responsibility: lazy declarative lit-html surface owner for the Welcome Screen
 * Studio Launchpad. Replaces innerHTML string mounting with fine-grained DOM
 * patching, live language-change updates, and automatic `data-surface` provenance.
 * Entry points: StudioLaunchpadSurface, mountStudioLaunchpadSurface.
 * Dependencies: ../runtime, ./view, ../../i18n, ../../application-shell/studio-launchpad.
 */
import { _i18nLang, t as defaultT } from '../../i18n';
import {
  launchStudioCard,
  type StudioCardId,
} from '../../application-shell/studio-launchpad';
import { defineSurface, type SurfaceHandle } from '../runtime';
import {
  renderStudioLaunchpad,
  type StudioLaunchpadState,
  type StudioLaunchpadViewPorts,
} from './view';

export interface MountStudioLaunchpadOptions {
  t?: (key: string) => string;
  onLaunchCard?: (cardId: StudioCardId) => void;
  onOpenEdition?: () => void;
  language?: string;
}

const handlesByHost = new WeakMap<HTMLElement, SurfaceHandle<StudioLaunchpadState>>();

export const StudioLaunchpadSurface = defineSurface<
  StudioLaunchpadState,
  StudioLaunchpadViewPorts
>({
  id: 'studio-launchpad',
  owner: 'frontend/src/surfaces/studio-launchpad/index.ts',
  render: renderStudioLaunchpad,
  setup(host, _ports, signal) {
    const win = host.ownerDocument.defaultView;
    if (!win) return;
    win.addEventListener(
      'tofu:language-change',
      () => {
        const handle = handlesByHost.get(host);
        if (handle && host.isConnected) {
          handle.update({ language: _i18nLang });
        }
      },
      { signal },
    );
  },
});

export function mountStudioLaunchpadSurface(
  host: HTMLElement,
  options: MountStudioLaunchpadOptions = {},
): SurfaceHandle<StudioLaunchpadState> {
  const language = options.language ?? _i18nLang;
  const existing = handlesByHost.get(host);
  if (existing && host.dataset.surface === StudioLaunchpadSurface.id) {
    existing.update({ language });
    return existing;
  }

  const fallbackT = defaultT as (key: string) => string;
  const ports: StudioLaunchpadViewPorts = {
    t: options.t ?? (key => fallbackT(key)),
    onLaunchCard: options.onLaunchCard ?? (cardId => { launchStudioCard(cardId); }),
    onOpenEdition: options.onOpenEdition ?? (() => {
      const action = window.TofuModules?.resolveAction?.('jumpToSetting');
      if (typeof action === 'function') action('edition');
    }),
  };

  const handle = StudioLaunchpadSurface.mount(host, { language }, ports);
  handlesByHost.set(host, handle);
  return handle;
}
