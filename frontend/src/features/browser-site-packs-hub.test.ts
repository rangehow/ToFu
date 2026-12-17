// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  clearPendingComposerIntent,
  peekPendingComposerIntent,
} from '../conversation/application/turn-intent';
import {
  buildSitePackEvidencePrompt,
  closeBrowserSitePacksHub,
  sortCuratedSitePacks,
  toggleBrowserSitePacksHub,
  type SitePackSummary,
} from './browser-site-packs-hub';
import { syncBrowserTopbar } from './devices-pill';
import type { DevicesSnapshot, DevicesStore } from './devices/live';

function makeSnapshot(connected: boolean): DevicesSnapshot {
  return {
    fleet: null,
    loading: false,
    disconnected: false,
    syncedAt: Date.now(),
    restartedAt: null,
    staleSources: [],
    ceilingReviews: new Map(),
    sources: {
      nodes: { state: 'ok', value: [] },
      permissions: { state: 'absent' },
      defaults: { state: 'absent' },
      browsers: {
        state: 'ok',
        value: connected
          ? [{ client_id: 'ext-1', label: 'Chrome', connected: true }] as unknown as NonNullable<NonNullable<DevicesSnapshot['sources']>['browsers']> extends { state: 'ok'; value: infer V } ? V : never
          : [],
      },
      waits: { state: 'ok', value: [] },
      home: { state: 'absent' },
    },
  };
}

describe('browser-site-packs-hub', () => {
  afterEach(() => {
    closeBrowserSitePacksHub();
    clearPendingComposerIntent(document);
    document.body.innerHTML = '';
  });

  it('sorts curated high-signal Site Packs first without dropping user packs', () => {
    const input: SitePackSummary[] = [
      { id: 'custom-erp', name: 'Internal ERP', domains: ['erp.internal'] },
      { id: 'xiaohongshu', name: 'Xiaohongshu', domains: ['xiaohongshu.com'], auth_projected: true },
      { id: 'douyin', name: 'Douyin', domains: ['douyin.com'], auth_projected: true },
    ];
    const sorted = sortCuratedSitePacks(input);
    expect(sorted.map(p => p.id)).toEqual(['xiaohongshu', 'douyin', 'custom-erp']);
    expect(buildSitePackEvidencePrompt(sorted[0]!)).toContain('Xiaohongshu');
    expect(buildSitePackEvidencePrompt(sorted[0]!)).toContain('xiaohongshu.com');
  });

  it('syncs topbar browser pill online/offline indicator from live snapshot', () => {
    document.body.innerHTML =
      '<button id="browserStatusTopbarBtn" data-connected="false"><span data-browser-topbar-label></span></button>';
    syncBrowserTopbar(makeSnapshot(true), document);
    expect(document.getElementById('browserStatusTopbarBtn')?.dataset.connected).toBe('true');

    syncBrowserTopbar(makeSnapshot(false), document);
    expect(document.getElementById('browserStatusTopbarBtn')?.dataset.connected).toBe('false');
  });

  it('renders extension online status and launches curated Site Pack prompt in 1 click', async () => {
    const trigger = document.createElement('button');
    document.body.append(trigger);
    const store = {
      snapshot: () => makeSnapshot(true),
      subscribe: () => () => {},
      refresh: vi.fn().mockResolvedValue(undefined),
      client: {},
    } as unknown as DevicesStore;
    const request = vi.fn().mockResolvedValue({
      packs: [
        {
          id: 'xiaohongshu',
          name: '小红书',
          domains: ['xiaohongshu.com'],
          auth_projected: true,
          operations: [{ name: 'search_notes', access: 'read' }, { name: 'note_detail', access: 'read' }],
        },
        {
          id: 'douyin',
          name: '抖音',
          domains: ['douyin.com'],
          auth_projected: true,
          operations: [{ name: 'search_videos', access: 'read' }],
        },
      ],
    });
    const prefillPrompt = vi.fn();

    toggleBrowserSitePacksHub(trigger, { store, request, prefillPrompt, doc: document });

    await vi.waitFor(() => {
      expect(document.querySelector('[data-site-pack-launch="xiaohongshu"]')).not.toBeNull();
    });
    const statusCard = document.querySelector<HTMLElement>('.browser-hub-popover__status');
    expect(statusCard?.dataset.browserConnected).toBe('true');

    document.querySelector<HTMLButtonElement>('[data-site-pack-launch="xiaohongshu"]')!.click();
    expect(prefillPrompt).toHaveBeenCalledTimes(1);
    expect(prefillPrompt.mock.calls[0]![0]).toContain('小红书');
    expect(prefillPrompt.mock.calls[0]![0]).toContain('xiaohongshu.com');
  });

  it('attaches compact Site Pack composer intent chip when no prefillPrompt override is supplied and clamps popover inside viewport', async () => {
    document.body.innerHTML = [
      '<button id="trigger"></button>',
      '<div class="input-box">',
      '  <div class="conv-status-strip"></div>',
      '  <div class="input-row"><textarea id="userInput"></textarea></div>',
      '</div>',
    ].join('');
    const trigger = document.getElementById('trigger') as HTMLButtonElement;
    trigger.getBoundingClientRect = () => ({
      top: 8, bottom: 36, left: 20, right: 80, width: 60, height: 28,
      x: 20, y: 8, toJSON: () => ({}),
    });
    Object.defineProperty(window, 'innerWidth', { value: 400, configurable: true });

    const store = {
      snapshot: () => makeSnapshot(false),
      subscribe: () => () => {},
      refresh: vi.fn().mockResolvedValue(undefined),
      client: {},
    } as unknown as DevicesStore;
    const request = vi.fn().mockResolvedValue({
      packs: [
        {
          id: 'xiaohongshu',
          name: '小红书',
          domains: ['xiaohongshu.com'],
          auth_projected: true,
          operations: [{ name: 'search_notes', access: 'read' }],
        },
      ],
    });

    toggleBrowserSitePacksHub(trigger, { store, request, doc: document });
    const popover = document.getElementById('browserSitePacksPopover')!;
    expect(popover).not.toBeNull();
    // On 400px viewport with 12px margin (popoverWidth = 376), right is clamped to 12px.
    expect(popover.style.right).toBe('12px');

    await vi.waitFor(() => {
      expect(document.querySelector('[data-site-pack-launch="xiaohongshu"]')).not.toBeNull();
    });
    document.querySelector<HTMLButtonElement>('[data-site-pack-launch="xiaohongshu"]')!.click();

    expect(document.getElementById('browserSitePacksPopover')).toBeNull();
    expect(peekPendingComposerIntent()).toEqual({
      intent: 'browser.site_pack.capture',
      params: { packId: 'xiaohongshu', packName: '小红书', domains: ['xiaohongshu.com'] },
      displayLabel: 'Site Pack: 小红书',
      badgeLabel: 'Site Pack: 小红书',
    });
    const chip = document.getElementById('composerTurnIntentChip')!;
    expect(chip).not.toBeNull();
    expect(chip.nextElementSibling?.className).toBe('input-row');
    expect(chip.querySelector('.composer-intent-chip__prefix')?.textContent).toBe('Site Pack');
    expect(chip.querySelector('.composer-intent-chip__value')?.textContent).toBe('小红书');
  });
});
