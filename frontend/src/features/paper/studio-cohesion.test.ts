// @vitest-environment jsdom
/**
 * Paper Studio cohesion regressions:
 * - Visibility-aware activity clock in `push-transport.ts`
 * - Listener teardown in `reader-prefs.ts` & `media-model-ui.ts`
 * - Declarative `lit-html` DOM identity, focus preservation, and XSS escaping
 *   across library, arXiv search, and proposal cards
 * - Cross-studio handoffs (Paper figure -> Media Studio, Paper Workbench -> Slides & Media Studio)
 */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { featureRegistry } from '../../feature-registry';
import { createPaperTaskObserver } from './push-transport';
import { renderPaperLibrary } from './library';
import { renderArxivSearchResults } from './arxiv-search';
import { mountPaperProposalCard, type PaperProposalCardDeps } from './proposal-card';
import type { Translator } from '../../i18n';
import { destroyReaderPrefsDismiss, togglePaperToolbarPopover } from './reader-prefs';
import { destroyMediaModelUi, toggleModelDropdown } from './media-model-ui';
import { frameFigures } from './report-article/figures';
import { destroyReportArticles, mountReportArticle } from './report-article/lifecycle';
import { mountPaperWorkbench, renderPaperWorkbench } from './workbench';

const registry = featureRegistry as unknown as Record<string, unknown>;

describe('Paper Studio lit-html cohesion, visibility timers, leaks, and cross-studio handoffs', () => {
  beforeEach(() => {
    document.body.replaceChildren();
    Object.defineProperty(document, 'hidden', { configurable: true, value: false });
  });

  afterEach(() => {
    vi.useRealTimers();
    destroyReaderPrefsDismiss();
    destroyMediaModelUi();
    destroyReportArticles();
    delete registry._paperLibrary;
    delete registry._paperFolders;
    delete registry._activePaperId;
    delete registry._activePaperFolderId;
    delete registry._paperLibraryLoading;
    delete registry._paperHash;
    delete registry._paperFileName;
    delete registry._paperArxivId;
    delete registry._paperParsedText;
    delete registry._openInMediaStudio;
    delete registry.exitPaperMode;
    delete registry.paperMode;
    delete registry.activeConvId;
    delete registry.pushSubscribe;
    delete registry.pushUnsubscribe;
    delete registry.submitTurnIntent;
  });

  it('pauses push-transport activity ticking while document.hidden is true and resumes immediately on wake', async () => {
    vi.useFakeTimers();
    const activity = vi.fn();
    registry.pushSubscribe = vi.fn();
    registry.pushUnsubscribe = vi.fn();

    const observer = createPaperTaskObserver({
      channel: 'paper',
      pollIntervalMs: 1200,
      state: () => ({ status: 'generating', lastEventAt: 1 }),
      taskId: () => 'paper-task-1',
      read: vi.fn(async () => Response.json({ ok: true, done: false, events: [] })),
      consume: vi.fn(() => false),
      snapshot: vi.fn(),
      terminal: vi.fn(),
      lost: vi.fn(),
      presentation: { render: vi.fn(), progress: vi.fn(), activity },
      warn: vi.fn(),
    });

    observer.startActivity();
    await vi.advanceTimersByTimeAsync(2000);
    expect(activity).toHaveBeenCalledTimes(2);

    // Tab becomes hidden -> interval clears cleanly and fires zero ticks.
    Object.defineProperty(document, 'hidden', { configurable: true, value: true });
    document.dispatchEvent(new Event('visibilitychange'));
    await vi.advanceTimersByTimeAsync(5000);
    expect(activity).toHaveBeenCalledTimes(2);

    // Tab wakes -> fires immediate activity refresh and resumes 1s cadence.
    Object.defineProperty(document, 'hidden', { configurable: true, value: false });
    document.dispatchEvent(new Event('visibilitychange'));
    expect(activity).toHaveBeenCalledTimes(3);
    await vi.advanceTimersByTimeAsync(2000);
    expect(activity).toHaveBeenCalledTimes(5);

    // stop() removes visibilitychange listener and clears all timers.
    observer.stop();
    expect(vi.getTimerCount()).toBe(0);
    Object.defineProperty(document, 'hidden', { configurable: true, value: true });
    document.dispatchEvent(new Event('visibilitychange'));
    Object.defineProperty(document, 'hidden', { configurable: true, value: false });
    document.dispatchEvent(new Event('visibilitychange'));
    await vi.advanceTimersByTimeAsync(3000);
    expect(activity).toHaveBeenCalledTimes(5);
  });

  it('cleans up toolbar popover and media model dropdown document listeners on destroy', () => {
    document.body.innerHTML = `
      <div class="paper-toolbar-popover-wrap">
        <button aria-controls="pop1" aria-expanded="false">Display</button>
        <div id="pop1" class="paper-toolbar-popover"></div>
      </div>
      <div id="podcastModelDropdown" class="paper-report-model-dropdown"></div>
    `;

    togglePaperToolbarPopover(undefined, 'pop1');
    expect(document.getElementById('pop1')?.classList.contains('open')).toBe(true);
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    expect(document.getElementById('pop1')?.classList.contains('open')).toBe(false);

    togglePaperToolbarPopover(undefined, 'pop1');
    destroyReaderPrefsDismiss();
    document.getElementById('pop1')?.classList.add('open');
    // Listener is detached so Escape no longer mutates stale popovers until re-bound.
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    expect(document.getElementById('pop1')?.classList.contains('open')).toBe(true);

    toggleModelDropdown(null, 'podcast');
    expect(document.getElementById('podcastModelDropdown')?.classList.contains('open')).toBe(true);
    document.body.click();
    expect(document.getElementById('podcastModelDropdown')?.classList.contains('open')).toBe(false);

    toggleModelDropdown(null, 'podcast');
    destroyMediaModelUi();
    document.getElementById('podcastModelDropdown')?.classList.add('open');
    document.body.click();
    expect(document.getElementById('podcastModelDropdown')?.classList.contains('open')).toBe(true);
  });

  it('preserves DOM identity & focus in lit-html Paper library and escapes XSS payloads in library & arXiv search', () => {
    const xssTitle = '<img src=x onerror=alert(1)>';
    const xssFolder = '<script>alert(2)</script>';
    document.body.innerHTML = '<div id="paperLibCount"></div><div id="paperLibraryList"></div><div id="paperPdfViewer"></div>';

    registry._paperFolders = [{ id: 'f1', name: xssFolder, order: 1, createdAt: 100 }];
    registry._paperLibrary = [
      { id: 'p1', title: xssTitle, folderId: 'f1', createdAt: Date.now(), pageCount: 12, hasReport: true },
      { id: 'p2', title: 'Second Paper', folderId: '', createdAt: Date.now(), pageCount: 8 },
    ];
    registry._activePaperId = 'p1';

    renderPaperLibrary();
    const list = document.getElementById('paperLibraryList')!;
    expect(list.querySelector('script')).toBeNull();
    expect(list.querySelector('[onerror]')).toBeNull();
    expect(list.textContent).toContain(xssTitle);
    expect(list.textContent).toContain(xssFolder);

    const selectBefore = list.querySelector<HTMLSelectElement>('[data-id="p2"] .paper-lib-item-folder')!;
    selectBefore.focus();
    expect(document.activeElement).toBe(selectBefore);

    // Switching active paper patches in place without replacing focused controls.
    registry._activePaperId = 'p2';
    renderPaperLibrary();
    expect(list.querySelector('[data-id="p2"] .paper-lib-item-folder')).toBe(selectBefore);
    expect(document.activeElement).toBe(selectBefore);

    // arXiv search preserves keyed card identity and escapes XSS payloads.
    renderArxivSearchResults(xssFolder, [
      { arxiv_id: '2501.00001', title: xssTitle, authors: ['Alice', 'Bob'], summary: 'Safe $E=mc^2$ summary' },
    ]);
    const viewer = document.getElementById('paperPdfViewer')!;
    expect(viewer.querySelector('script')).toBeNull();
    expect(viewer.querySelector('[onerror]')).toBeNull();
    expect(viewer.textContent).toContain(xssTitle);
    const cardBefore = viewer.querySelector('.paper-result-card');
    renderArxivSearchResults(xssFolder, [
      { arxiv_id: '2501.00001', title: xssTitle, authors: ['Alice', 'Bob'], summary: 'Safe $E=mc^2$ summary' },
    ]);
    expect(viewer.querySelector('.paper-result-card')).toBe(cardBefore);
  });

  it('preserves open <details> state in lit-html proposal cards across hunk updates and escapes untrusted text', async () => {
    const host = document.createElement('div');
    host.className = 'paper-proposal';
    host.dataset.paperProposal = 'prop-1';
    document.body.appendChild(host);

    const xssPath = 'sections/<img src=x onerror=alert(1)>.tex';
    const initialProposal = {
      schema_version: 'paper-proposal-v1' as const,
      proposal_id: 'prop-1',
      document_id: 'doc-1',
      conv_id: 'conv-1',
      created_at: 1000,
      status: 'pending' as const,
      edits: [
        { index: 0, path: 'main.tex', description: 'Fix typo', search: 'teh', replace: 'the', status: 'pending' as const },
        { index: 1, path: xssPath, description: '<script>alert(2)</script>', search: 'a', replace: 'b', status: 'pending' as const },
      ],
    };
    const afterAccept = {
      ...initialProposal,
      status: 'partial' as const,
      edits: [
        { ...initialProposal.edits[0], status: 'applied' as const },
        initialProposal.edits[1],
      ],
    };

    const api = {
      getProposal: vi.fn(async () => initialProposal),
      acceptProposal: vi.fn(async () => afterAccept),
      rejectProposal: vi.fn(async () => afterAccept),
    } as unknown as PaperProposalCardDeps['api'];
    const onApplied = vi.fn();

    await mountPaperProposalCard(host, {
      api,
      tr: ((key: string) => key) as unknown as Translator,
      onApplied,
    });

    expect(host.querySelector('script')).toBeNull();
    expect(host.querySelector('[onerror]')).toBeNull();
    const hunk1 = host.querySelector<HTMLDetailsElement>('[data-proposal-index="1"]')!;
    hunk1.open = true;

    host.querySelector<HTMLButtonElement>('[data-proposal-index="0"] .paper-proposal-accept')?.click();
    await vi.waitFor(() => {
      expect(onApplied).toHaveBeenCalledTimes(1);
    });

    // Keyed lit-html repeat preserves hunk 1's DOM element and open disclosure state.
    expect(host.querySelector('[data-proposal-index="1"]')).toBe(hunk1);
    expect(hunk1.open).toBe(true);
  });

  it('dispatches Paper figure -> Media Studio and Paper Workbench -> Slides/Media cross-studio handoffs', () => {
    const openMediaSpy = vi.fn();
    const exitPaperSpy = vi.fn();
    const openImageZoomSpy = vi.fn();
    registry._openInMediaStudio = openMediaSpy;
    registry.exitPaperMode = exitPaperSpy;
    registry.paperMode = true;

    // 1. Report article figure -> Refine in Media Studio (must not fire zoom lightbox)
    const host = document.createElement('div');
    const article = document.createElement('article');
    article.className = 'paper-report-article';
    const p = document.createElement('p');
    const img = document.createElement('img');
    img.src = 'http://localhost/api/paper/figures/fig1.png';
    img.alt = 'Architecture overview';
    p.appendChild(img);
    article.appendChild(p);
    host.appendChild(article);
    document.body.appendChild(host);

    frameFigures(article, () => 'Refine in Media Studio');
    mountReportArticle(host, article, {
      openImage: openImageZoomSpy,
      reducedMotion: () => true,
    });
    const refineBtn = article.querySelector<HTMLButtonElement>('[data-paper-figure-refine]')!;
    expect(refineBtn).toBeTruthy();
    refineBtn.click();

    expect(openImageZoomSpy).not.toHaveBeenCalled();
    expect(exitPaperSpy).toHaveBeenCalledTimes(1);
    expect(openMediaSpy).toHaveBeenCalledWith(expect.objectContaining({
      modality: 'image',
      assetUrl: 'http://localhost/api/paper/figures/fig1.png',
      prompt: 'Architecture overview',
      sourceStudio: 'paper',
    }));

    // 2. Paper Workbench -> Turn into Slides & Open in Media Studio
    document.body.innerHTML = `
      <div id="paperModeContainer">
        <div class="paper-tabs"></div>
        <div class="paper-tab-panel" data-tab="report"></div>
        <div class="paper-tab-panel" data-tab="qa"></div>
      </div>
    `;
    registry._paperHash = 'abc1234567';
    registry._paperFileName = 'Attention Is All You Need.pdf';
    registry._paperArxivId = '1706.03762';
    registry.activeConvId = 'conv-paper-1';
    registry.paperMode = true;

    const sendIntentSpy = vi.fn(async () => ({ ok: true }));
    registry.submitTurnIntent = sendIntentSpy;
    const prevSubmit = window.fetch;
    window.fetch = vi.fn(async () => new Response(JSON.stringify({ ok: true }), { status: 200 })) as unknown as typeof fetch;

    try {
      mountPaperWorkbench();
      renderPaperWorkbench();

      const mediaBtn = document.querySelector<HTMLButtonElement>('[data-paper-handoff="media"]')!;
      expect(mediaBtn).toBeTruthy();
      expect(mediaBtn.disabled).toBe(false);
      mediaBtn.click();
      expect(openMediaSpy).toHaveBeenCalledWith(expect.objectContaining({
        modality: 'image',
        prompt: 'Attention Is All You Need',
        sourceStudio: 'paper',
      }));

      const slidesBtn = document.querySelector<HTMLButtonElement>('[data-paper-handoff="slides"]')!;
      expect(slidesBtn).toBeTruthy();
      slidesBtn.click();
      expect(exitPaperSpy).toHaveBeenCalled();
    } finally {
      window.fetch = prevSubmit;
    }
  });
});
