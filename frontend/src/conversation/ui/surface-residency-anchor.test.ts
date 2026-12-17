// @vitest-environment jsdom
/** Surface residency skips eager scrollTop reads when following the tail or hidden under world. */
import { afterEach, expect, it, vi } from 'vitest';
import type { ScrollAnchorPort } from './surface-contracts';
import type { SurfaceEngineState } from './surface-lane-reconciler';
import { createSurfaceResidency } from './surface-residency';
import { conversationWindowOptions } from './surface-windowing';

const cleanups: Array<() => void> = [];
afterEach(() => { cleanups.splice(0).reverse().forEach(dispose => dispose()); });

function makeState(): SurfaceEngineState {
  return {
    disposed: false,
    currentConversationId: 'conv-1',
    latestViewModel: null,
    viewportBlockBudget: 40,
    laneWindows: new Map(),
    laneBudgets: new Map(),
    laneCaps: new Map(),
    lanesById: new Map(),
  };
}

function makeResidency(config: {
  following?: boolean;
  withAnchor?: boolean;
  workspace?: string;
  dock?: string;
} = {}) {
  const prevWorkspace = document.body.dataset.workspace;
  const prevDock = document.body.dataset.conversationDock;
  const prevLanding = document.documentElement.dataset.landing;
  if (config.workspace === undefined) delete document.body.dataset.workspace;
  else document.body.dataset.workspace = config.workspace;
  if (config.dock === undefined) delete document.body.dataset.conversationDock;
  else document.body.dataset.conversationDock = config.dock;
  delete document.documentElement.dataset.landing;

  const viewport = document.createElement('main');
  const root = document.createElement('section');
  viewport.append(root);
  document.body.append(viewport);

  let scrollTop = 320;
  let scrollTopReads = 0;
  Object.defineProperty(viewport, 'scrollTop', {
    configurable: true,
    get: () => { scrollTopReads += 1; return scrollTop; },
    set: (value: number) => { scrollTop = value; },
  });

  let following = config.following ?? false;
  const capture = vi.fn(() => ({ following }));
  const restore = vi.fn();
  const scrollAnchor: ScrollAnchorPort | null = config.withAnchor === false ? null : {
    get following() { return following; },
    capture,
    restore,
  };

  const residency = createSurfaceResidency({
    root,
    options: { scrollViewport: viewport },
    windowOptions: conversationWindowOptions(undefined),
    scrollAnchor,
    state: makeState(),
    blockWindows: new Map(),
    blockWindowEnds: new Map(),
    laneTurnContainers: () => new Map(),
    resolveRegion: () => undefined,
    commit: () => {},
  });

  cleanups.push(() => {
    residency.dispose();
    viewport.remove();
    if (prevWorkspace === undefined) delete document.body.dataset.workspace;
    else document.body.dataset.workspace = prevWorkspace;
    if (prevDock === undefined) delete document.body.dataset.conversationDock;
    else document.body.dataset.conversationDock = prevDock;
    if (prevLanding === undefined) delete document.documentElement.dataset.landing;
    else document.documentElement.dataset.landing = prevLanding;
  });

  return {
    residency,
    capture,
    restore,
    get scrollTopReads() { return scrollTopReads; },
    setFollowing: (next: boolean) => { following = next; },
  };
}

it('skips scrollViewport.scrollTop reads on init and withScrollAnchor while following', () => {
  const f = makeResidency({ following: true, workspace: 'chat' });
  expect(f.scrollTopReads).toBe(0);

  let wrote = false;
  f.residency.withScrollAnchor(() => { wrote = true; });
  expect(wrote).toBe(true);
  expect(f.capture).toHaveBeenCalledTimes(1);
  expect(f.restore).toHaveBeenCalledTimes(1);
  expect(f.scrollTopReads).toBe(0);

  // Once follow is suspended, withScrollAnchor reads scrollTop normally.
  f.setFollowing(false);
  f.residency.withScrollAnchor(() => {});
  expect(f.scrollTopReads).toBe(2);
});

it('reads scrollViewport.scrollTop on init and withScrollAnchor when not following and visible', () => {
  const f = makeResidency({ following: false, workspace: 'chat' });
  expect(f.scrollTopReads).toBe(1);

  f.residency.withScrollAnchor(() => {});
  expect(f.scrollTopReads).toBe(3);
});

it('skips scrollViewport.scrollTop when no scrollAnchor is supplied and hidden under world workspace', () => {
  const hidden = makeResidency({ withAnchor: false, workspace: 'world' });
  expect(hidden.scrollTopReads).toBe(0);
  hidden.residency.withScrollAnchor(() => {});
  expect(hidden.scrollTopReads).toBe(0);

  const docked = makeResidency({ withAnchor: false, workspace: 'world', dock: 'chat' });
  expect(docked.scrollTopReads).toBe(1);
  docked.residency.withScrollAnchor(() => {});
  expect(docked.scrollTopReads).toBe(2);

  const visible = makeResidency({ withAnchor: false, workspace: 'chat' });
  expect(visible.scrollTopReads).toBe(1);
  visible.residency.withScrollAnchor(() => {});
  expect(visible.scrollTopReads).toBe(2);
});
