// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { TurnEvidenceLedger } from '../api/conversation-sync.generated';
import {
  disposeTurnEvidence,
  evidenceLedgerSignature,
  mountTurnEvidence,
  resolveTurnEvidence,
} from './evidence-presenter';

const sampleLedger = (): TurnEvidenceLedger => ({
  version: 1,
  sources: [
    {
      id: 'S1',
      url: 'https://blog.rust-lang.org/2025/02/20/Rust-1.85.0/',
      domain: 'blog.rust-lang.org',
      title: 'Announcing Rust 1.85.0',
      publisher: 'Rust Blog',
      published: '2025-02-20',
      excerpt: 'Async closures are now stabilized in Rust 1.85.',
      fetched: true,
    },
    {
      id: 'S2',
      url: 'https://tokio.rs/tokio/tutorial',
      domain: 'tokio.rs',
      title: 'Tokio Async Runtime Tutorial',
      excerpt: 'Tokio is an asynchronous runtime for Rust.',
      fetched: false,
    },
  ],
  media: [
    {
      id: 'M1',
      kind: 'image',
      assetId: 'asset_a1b2c3d4_png',
      url: '/api/response-assets/asset_a1b2c3d4_png',
      alt: 'Latency chart',
      caption: 'P95 latency across runtimes',
      mime: 'image/png',
      width: 1280,
      height: 720,
    },
    {
      id: 'M2',
      kind: 'image',
      assetId: 'asset_e5f60718_png',
      url: '/api/response-assets/asset_e5f60718_png',
      alt: 'Memory chart',
      caption: 'Peak RSS comparison',
      mime: 'image/png',
      width: 1280,
      height: 720,
    },
  ],
});

beforeEach(() => {
  Object.defineProperty(HTMLDialogElement.prototype, 'showModal', {
    configurable: true,
    value(this: HTMLDialogElement) {
      this.open = true;
    },
  });
  Object.defineProperty(HTMLDialogElement.prototype, 'close', {
    configurable: true,
    value(this: HTMLDialogElement) {
      this.open = false;
    },
  });
});

afterEach(() => {
  document.body.replaceChildren();
  vi.restoreAllMocks();
});

describe('Turn evidence presenter', () => {
  it('activates streaming [S#] citation pills without remote fetches and opens accessible source dialog', () => {
    const fetchSpy = vi.spyOn(globalThis, 'fetch');
    const block = document.createElement('section');
    const body = document.createElement('div');
    body.innerHTML = '<p>Rust 1.85 stabilized async closures [S1] alongside Tokio [S2] and unknown [S99].</p><pre><code>[S1]</code></pre>';
    block.append(body);
    document.body.append(block);

    const ledger = { ...sampleLedger(), media: [] };
    const mutated = mountTurnEvidence(
      block,
      body,
      ledger,
      {
        scope: 'conv:turn-1',
        proseSignature: body.innerHTML,
        evidenceSignature: evidenceLedgerSignature({ evidenceLedger: ledger }),
        terminal: true,
        deliverable: true,
      },
      {},
    );
    expect(mutated).toBe(true);
    const pills = body.querySelectorAll<HTMLButtonElement>('.rich-evidence-pill');
    expect(pills).toHaveLength(2);
    expect(pills[0].dataset.evidenceSource).toBe('S1');
    expect(pills[0].textContent).toBe('1');
    expect(pills[0].getAttribute('aria-label')).toContain('Announcing Rust 1.85.0');
    expect(pills[0].title).toContain('blog.rust-lang.org');
    expect(pills[1].dataset.evidenceSource).toBe('S2');
    expect(pills[1].textContent).toBe('2');
    // Code block and unknown handle remain untouched text.
    expect(body.querySelector('code')?.textContent).toBe('[S1]');
    expect(body.textContent).toContain('[S99]');

    // Clicking S1 opens a native dialog with grounded excerpt and safe link — zero network fetches.
    pills[0].click();
    const dialog = document.querySelector('dialog');
    expect(dialog).not.toBeNull();
    expect(dialog?.textContent).toContain('Async closures are now stabilized');
    const link = dialog?.querySelector('a');
    expect(link?.href).toBe('https://blog.rust-lang.org/2025/02/20/Rust-1.85.0/');
    expect(link?.rel).toBe('noopener noreferrer');
    expect(fetchSpy).not.toHaveBeenCalled();

    // Sources section renders a clean header trigger plus Gemini-style source cards.
    const trigger = block.querySelector<HTMLButtonElement>('.rich-sources-trigger');
    expect(trigger).not.toBeNull();
    expect(trigger?.textContent).toContain('Sources');
    expect(trigger?.querySelector('.rich-sources-count')?.textContent).toBe('2');
    expect(trigger?.querySelector('.rich-evidence-monogram')).toBeNull();
    expect(block.querySelector('.rich-sources-cited-count')?.textContent).toContain('2 cited');
    const sourceCards = block.querySelectorAll<HTMLButtonElement>('.rich-sources-card');
    expect(sourceCards).toHaveLength(2);
    expect(sourceCards[0].dataset.evidenceSource).toBe('S1');
    expect(sourceCards[0].dataset.cited).toBe('true');
    expect(sourceCards[0].textContent).toContain('blog.rust-lang.org');
    expect(sourceCards[0].textContent).toContain('Announcing Rust 1.85.0');
    expect(sourceCards[0].querySelector('.rich-sources-card-index')?.textContent).toBe('1');
    expect(sourceCards[1].textContent).toContain('tokio.rs');
    trigger?.click();
    const drawer = document.querySelector('dialog.ui-drawer');
    expect(drawer).not.toBeNull();
    expect(drawer?.querySelectorAll('.rich-source-card')).toHaveLength(2);

    disposeTurnEvidence(body);
    expect(document.querySelector('dialog')).toBeNull();
  });

  it('opens the grounded source preview from a source card without remote fetches', () => {
    const fetchSpy = vi.spyOn(globalThis, 'fetch');
    const block = document.createElement('section');
    const body = document.createElement('div');
    body.innerHTML = '<p>Tokio [S2] is an async runtime.</p>';
    block.append(body);
    document.body.append(block);

    const ledger = { ...sampleLedger(), media: [] };
    mountTurnEvidence(
      block,
      body,
      ledger,
      {
        scope: 'conv:turn-card',
        proseSignature: body.innerHTML,
        evidenceSignature: evidenceLedgerSignature({ evidenceLedger: ledger }),
        terminal: true,
        deliverable: true,
      },
      {},
    );

    const cards = block.querySelectorAll<HTMLButtonElement>('.rich-sources-card');
    expect(cards).toHaveLength(2);
    expect(cards[0].dataset.cited).toBeUndefined();
    expect(cards[1].dataset.cited).toBe('true');
    cards[1].click();
    const dialog = document.querySelector('dialog');
    expect(dialog).not.toBeNull();
    expect(dialog?.textContent).toContain('Tokio is an asynchronous runtime');
    expect(dialog?.querySelector('a')?.getAttribute('href')).toBe('https://tokio.rs/tokio/tutorial');
    expect(fetchSpy).not.toHaveBeenCalled();
    disposeTurnEvidence(body);
  });

  it('renders inline ![[M1,M2]] side-by-side media strip with aspect-ratio frames and lightbox preview', async () => {
    const block = document.createElement('section');
    const body = document.createElement('div');
    body.innerHTML = '<p>Visual benchmarks:</p><p>![[M1, M2]]</p>';
    block.append(body);
    document.body.append(block);

    const preview = vi.fn();
    const createObjectURL = vi.spyOn(URL, 'createObjectURL').mockReturnValue('blob:mock-image');
    const revokeObjectURL = vi.spyOn(URL, 'revokeObjectURL').mockImplementation(() => {});
    const ledger = sampleLedger();

    mountTurnEvidence(
      block,
      body,
      ledger,
      {
        scope: 'conv:turn-2',
        proseSignature: body.innerHTML,
        evidenceSignature: evidenceLedgerSignature({ evidenceLedger: ledger }),
        terminal: true,
        deliverable: true,
      },
      {
        asset: async () => new Blob([new Uint8Array([137, 80, 78, 71])], { type: 'image/png' }),
        previewImage: preview,
      },
    );

    const strip = body.querySelector<HTMLElement>('.rich-media-strip');
    expect(strip).not.toBeNull();
    expect(strip?.dataset.mediaCount).toBe('2');
    expect(strip?.querySelectorAll('.rich-media-tile')).toHaveLength(2);
    // Embedded inline media must not be duplicated in the auto-media footer.
    expect(block.querySelector('.rich-evidence-media-auto')).toBeNull();

    await Promise.resolve();
    await Promise.resolve();
    expect(createObjectURL).toHaveBeenCalledTimes(2);
    const img = strip!.querySelector<HTMLImageElement>('img.rich-media-img')!;
    // Hidden lazy images can wait forever for a layout box before firing load.
    expect(img.hidden && img.loading === 'lazy').toBe(false);
    const fallback = strip!.querySelector<HTMLAnchorElement>('.rich-media-status a')!;
    expect(fallback.getAttribute('href')).toBe(`/api/response-assets/${ledger.media[0]!.assetId}`);
    img.dispatchEvent(new Event('error'));
    expect(fallback.parentElement?.hidden).toBe(false);
    img.dispatchEvent(new Event('load'));
    expect(fallback.parentElement?.hidden).toBe(true);
    expect(img.hidden).toBe(false);
    img.click();
    expect(preview).toHaveBeenCalledWith('blob:mock-image');

    disposeTurnEvidence(body);
    expect(revokeObjectURL).toHaveBeenCalled();
  });

  it('automatically displays unembedded Turn media side-by-side when prose has no ![[M#]] token', () => {
    const block = document.createElement('section');
    const body = document.createElement('div');
    body.innerHTML = '<p>Generated two concept plates for comparison.</p>';
    block.append(body);
    document.body.append(block);

    const ledger = sampleLedger();
    mountTurnEvidence(
      block,
      body,
      ledger,
      {
        scope: 'conv:turn-3',
        proseSignature: body.innerHTML,
        evidenceSignature: evidenceLedgerSignature({ evidenceLedger: ledger }),
        terminal: true,
        deliverable: true,
      },
      { asset: async () => new Blob([new Uint8Array([137, 80, 78, 71])], { type: 'image/png' }) },
    );

    const autoStrip = block.querySelector<HTMLElement>('.rich-evidence-media-auto .rich-media-strip');
    expect(autoStrip).not.toBeNull();
    expect(autoStrip?.dataset.mediaCount).toBe('2');
    disposeTurnEvidence(body);
  });

  it('gracefully derives sources from legacy web_search toolRounds when evidenceLedger is absent', () => {
    const derived = resolveTurnEvidence({
      toolRounds: [
        {
          toolName: 'web_search',
          results: [
            { title: 'Legacy Result', url: 'https://example.org/legacy', snippet: 'Legacy snippet', fetched: true },
            { title: 'Bad', url: 'javascript:alert(1)' },
          ],
        },
      ],
    });
    expect(derived?.sources).toHaveLength(1);
    expect(derived?.sources[0].id).toBe('S1');
    expect(derived?.sources[0].domain).toBe('example.org');
  });
});
