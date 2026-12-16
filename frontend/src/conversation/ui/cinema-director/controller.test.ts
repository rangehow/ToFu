// @vitest-environment jsdom
import { beforeAll, describe, expect, it, vi } from 'vitest';
import { setLanguage } from '../../../i18n';
import zhMessages from '../../../i18n/locales/zh.json';
import { createCinemaDirectorController, type CinemaApiFacade } from './controller';

beforeAll(async () => {
  const prevFetch = globalThis.fetch;
  globalThis.fetch = vi.fn(async () => new Response(JSON.stringify(zhMessages), {
    status: 200,
    headers: { 'content-type': 'application/json' },
  })) as unknown as typeof fetch;
  try {
    await setLanguage('zh');
  } finally {
    globalThis.fetch = prevFetch;
  }
});

function setupDom(): void {
  document.body.innerHTML = `
    <div class="input-box">
      <div class="cinema-toolbar deliverable-bar" id="deliverableStudioBar">
        <div class="cinema-stage-stepper" id="cinemaStageStepper" hidden></div>
        <div class="deliverable-summary-pills" id="deliverableSummaryPills"></div>
        <span class="cinema-spend-pill" id="cinemaSpendPill" hidden></span>
        <button id="cinemaDrawerToggleBtn" data-cinema-action="toggle-drawer">
          <span id="cinemaArtifactsCount">0</span>
        </button>
        <div class="cinema-artifacts-drawer" id="cinemaArtifactsDrawer"></div>
      </div>
    </div>
    <button id="launchStudio" data-cinema-action="open-slide-studio" data-deck-path="slides/q4.pptx" data-slide-page="1" data-conv-id="conv-1">Open Studio</button>
    <button id="launchVideo" data-cinema-action="zoom-video" data-cinema-src="/api/v4/motion/cinema/file?conv_id=conv-1&path=renders/demo.mp4" data-cinema-vtt="/api/v4/motion/cinema/file?conv_id=conv-1&path=renders/demo.vtt" data-cinema-caption="Demo Film">Theater</button>
  `;
}

describe('cinema-director controller, categorized drawer, Video Theater & Interactive Slide Studio', () => {
  it('filters deliverables in the drawer, opens Video Theater with subtitles & speed controls, and live-patches PPTX in Slide Studio', async () => {
    setupDom();
    const sentPrompts: string[] = [];
    const patchPayloads: Record<string, unknown>[] = [];

    const api: CinemaApiFacade = {
      cinemaFileUrl: (cid, p) => `/api/v4/motion/cinema/file?conv_id=${encodeURIComponent(cid)}&path=${encodeURIComponent(p)}`,
      cinemaWorkspace: vi.fn(async () => ({
        data: {
          conv_id: 'conv-1',
          has_deliverables: true,
          has_slides: true,
          has_cinema: true,
          slides: [{ name: 'q4.pptx', path: 'slides/q4.pptx', kind: 'slides', editable: true, slide_count: 2, theme_preset: 'midnight_tech' }],
          artifacts: [
            { name: 'q4.pptx', path: 'slides/q4.pptx', kind: 'slides', editable: true, slide_count: 2, theme_preset: 'midnight_tech' },
            { name: 'demo.mp4', path: 'renders/demo.mp4', kind: 'video', subtitle_vtt: 'renders/demo.vtt' },
            { name: 'narration.wav', path: 'audio/narration.wav', kind: 'audio' },
          ],
        },
      })),
      cinemaApproveQuote: vi.fn(async () => ({ ok: true })),
      cinemaSubmitTaste: vi.fn(async () => ({ ok: true })),
      cinemaSlidesManifest: vi.fn(async () => ({
        data: {
          ok: true,
          editable: true,
          title: 'Q4 Review',
          slide_count: 2,
          theme_preset: 'midnight_tech',
          available_themes: [
            { id: 'midnight_tech', name: 'Midnight Tech', colors: { bg: '#0b1020', accent: '#38bdf8', ink: '#f8fafc' } },
            { id: 'executive_navy', name: 'Executive Navy', colors: { bg: '#ffffff', accent: '#1d4ed8', ink: '#0f172a' } },
          ],
          pages: [
            {
              page: 1,
              title: 'Cover',
              layout: 'cover',
              notes: 'Opening remark',
              elements: [
                { elementId: 'p1-title', elementType: 'text', text: 'Q4 Review', style: { fontSize: 40, color: '#f8fafc', bold: true, align: 'left' } },
              ],
            },
            { page: 2, title: 'Metrics', layout: 'kpi_grid', notes: '', elements: [] },
          ],
          pptx_qa: { ok: true, slide_count: 2, issues: [] },
        },
      })),
      cinemaSlidesPageHtmlUrl: (cid, p, page, rev) =>
        `/api/v4/motion/cinema/slides/page-html?conv_id=${cid}&path=${encodeURIComponent(p)}&page=${page}&v=${rev || 1}`,
      cinemaSlidesPatch: vi.fn(async (body) => {
        patchPayloads.push(body);
        return {
          data: {
            ok: true,
            manifest: {
              ok: true,
              editable: true,
              title: 'Q4 Review',
              slide_count: 2,
              theme_preset: (body.theme_preset as string) || 'midnight_tech',
              available_themes: [
                { id: 'midnight_tech', name: 'Midnight Tech', colors: { bg: '#0b1020', accent: '#38bdf8', ink: '#f8fafc' } },
                { id: 'executive_navy', name: 'Executive Navy', colors: { bg: '#ffffff', accent: '#1d4ed8', ink: '#0f172a' } },
              ],
              pages: [
                {
                  page: 1,
                  title: 'Cover Updated',
                  layout: 'cover',
                  notes: (body.notes as string) || 'Opening remark',
                  elements: [
                    { elementId: 'p1-title', elementType: 'text', text: 'Q4 Review Updated', style: { fontSize: 40, color: '#f8fafc', bold: true, align: 'left' } },
                  ],
                },
                { page: 2, title: 'Metrics', layout: 'kpi_grid', notes: '', elements: [] },
              ],
              pptx_qa: { ok: true, slide_count: 2, issues: [] },
            },
          },
        };
      }),
    };

    const sentIntents: Array<{ intent: string; params?: Record<string, unknown>; displayLabel?: string }> = [];
    const ctrl = createCinemaDirectorController({
      getConvId: () => 'conv-1',
      getApi: () => api,
      submitIntent: (intent) => { sentIntents.push(intent); },
      sendPrompt: (txt) => sentPrompts.push(txt),
      fillPrompt: () => {},
      showToast: () => {},
    });
    ctrl.install(document);
    await ctrl.refresh('conv-1');

    expect(document.querySelector('.input-box')?.classList.contains('deliverables-active')).toBe(true);
    expect(document.getElementById('deliverableSummaryPills')?.textContent).toContain('PPT (1)');
    expect(document.getElementById('deliverableSummaryPills')?.textContent).toContain('视频 (1)');
    expect(document.getElementById('deliverableSummaryPills')?.textContent).toContain('音频 (1)');

    // Open drawer and test category filter tab ("slides")
    document.getElementById('cinemaDrawerToggleBtn')?.click();
    const drawer = document.getElementById('cinemaArtifactsDrawer')!;
    expect(drawer.querySelectorAll('.cinema-drawer-item').length).toBe(3);
    expect(drawer.querySelector('video track[kind="subtitles"]')).toBeTruthy();
    drawer.querySelector<HTMLButtonElement>('[data-cinema-action="drawer-filter"][data-drawer-filter="slides"]')?.click();
    expect(drawer.querySelectorAll('.cinema-drawer-item').length).toBe(1);

    // Open Video Theater Lightbox with subtitle track & adjust playback speed
    document.getElementById('launchVideo')?.click();
    await vi.waitFor(() => {
      expect(document.getElementById('cinemaLightbox')).toBeTruthy();
    }, { timeout: 10000 });
    const lb = document.getElementById('cinemaLightbox')!;
    expect(lb.querySelector('video track[kind="subtitles"]')?.getAttribute('src')).toContain('demo.vtt');
    lb.querySelector<HTMLButtonElement>('[data-cinema-action="video-speed"][data-speed="1.5"]')?.click();
    expect(lb.querySelector<HTMLVideoElement>('video')?.playbackRate).toBe(1.5);
    lb.querySelector<HTMLButtonElement>('[data-cinema-action="close-lightbox"]')?.click();
    expect(document.getElementById('cinemaLightbox')).toBeNull();

    // Open Interactive Slide Deck Studio modal, edit text + notes, and switch theme preset
    document.getElementById('launchStudio')?.click();
    await vi.waitFor(() => {
      expect(document.getElementById('cinemaSlideStudioModal')).toBeTruthy();
      expect(document.querySelector('[data-studio-iframe]')).toBeTruthy();
    }, { timeout: 10000 });
    const modal = document.getElementById('cinemaSlideStudioModal')!;
    const iframe = modal.querySelector<HTMLIFrameElement>('[data-studio-iframe]')!;
    expect(iframe.getAttribute('sandbox')).toBe('allow-same-origin');
    expect(iframe.getAttribute('src')).toContain('/api/v4/motion/cinema/slides/page-html');

    const textArea = modal.querySelector<HTMLTextAreaElement>('[data-studio-el-text]')!;
    textArea.value = 'Q4 Review Updated';
    const notesArea = modal.querySelector<HTMLTextAreaElement>('[data-studio-notes]')!;
    notesArea.value = 'New keynote intro';
    modal.querySelector<HTMLButtonElement>('[data-studio-action="save-page"]')?.click();
    await new Promise((r) => setTimeout(r, 20));

    expect(patchPayloads[0]).toMatchObject({
      conv_id: 'conv-1',
      path: 'slides/q4.pptx',
      page: 1,
      notes: 'New keynote intro',
      ops: [{ op: 'set_text', target: 'p1-title', text: 'Q4 Review Updated' }],
    });

    // Zero-LLM instant theme preset switch
    modal.querySelector<HTMLButtonElement>('[data-studio-action="apply-theme"][data-theme-id="executive_navy"]')?.click();
    await new Promise((r) => setTimeout(r, 20));
    expect(patchPayloads[1]).toMatchObject({
      conv_id: 'conv-1',
      path: 'slides/q4.pptx',
      theme_preset: 'executive_navy',
    });

    // Convert PPT notes to narrated video handoff (typed TurnIntent when cinemaSlidesToVideo is absent)
    modal.querySelector<HTMLButtonElement>('[data-studio-action="to-narrated-video"]')?.click();
    expect(document.getElementById('cinemaSlideStudioModal')).toBeNull();
    expect(sentIntents[0]).toMatchObject({
      intent: 'slides.to_video',
      params: { deckPath: 'slides/q4.pptx' },
    });
    expect(sentPrompts).toHaveLength(0);
  });

  it('supports flicker-free page switching, miniature rail previews, chart/table/bounds/add-element editing, page ops, undo/redo, direct slides_to_video, and Video Theater subtitle redub', async () => {
    setupDom();
    const patchPayloads: Record<string, unknown>[] = [];
    const videoExports: Record<string, unknown>[] = [];
    const subtitleSaves: Record<string, unknown>[] = [];

    const makeManifest = (opts?: { canUndo?: boolean; canRedo?: boolean; pageCount?: number }) => ({
      ok: true,
      editable: true,
      title: 'Bilingual Pitch',
      width: 1280,
      height: 720,
      slide_count: opts?.pageCount ?? 2,
      theme_preset: 'editorial_ink',
      history: {
        version: 2,
        cursor: 1,
        total: 2,
        can_undo: opts?.canUndo ?? true,
        can_redo: opts?.canRedo ?? false,
      },
      pages: [
        {
          page: 1,
          title: 'Revenue Chart',
          layout: 'chart_insight',
          notes: '[Host]: Revenue grew 42% YoY.',
          elements: [
            {
              elementId: 'p1-chart',
              elementType: 'chart',
              bounds: [80, 140, 640, 420],
              chart: {
                chartType: 'column',
                title: 'Quarterly Revenue',
                categories: ['Q1', 'Q2', 'Q3'],
                series: [{ name: 'ARR', values: [12, 18, 26] }],
              },
            },
            {
              elementId: 'p1-table',
              elementType: 'table',
              bounds: [760, 140, 440, 260],
              table: {
                rows: [
                  ['Metric', 'Value'],
                  ['NRR', '128%'],
                ],
              },
            },
          ],
        },
        {
          page: 2,
          title: 'Next Steps',
          layout: 'closing',
          notes: '[Analyst]: Ship in Q4.',
          elements: [
            { elementId: 'p2-title', elementType: 'text', bounds: [80, 100, 1000, 80], text: 'Next Steps' },
          ],
        },
      ],
      pptx_qa: { ok: true, slide_count: 2, issues: [] },
    });

    const api: CinemaApiFacade = {
      cinemaFileUrl: (cid, p) => `/api/v4/motion/cinema/file?conv_id=${encodeURIComponent(cid)}&path=${encodeURIComponent(p)}`,
      cinemaWorkspace: vi.fn(async () => ({ data: { conv_id: 'conv-1', has_deliverables: true, artifacts: [] } })),
      cinemaApproveQuote: vi.fn(async () => ({ ok: true })),
      cinemaSubmitTaste: vi.fn(async () => ({ ok: true })),
      cinemaSlidesManifest: vi.fn(async () => ({ data: makeManifest() })),
      cinemaSlidesPageHtmlUrl: (cid, p, page, rev) =>
        `/api/v4/motion/cinema/slides/page-html?conv_id=${cid}&path=${encodeURIComponent(p)}&page=${page}&v=${rev || 1}`,
      cinemaSlidesPatch: vi.fn(async (body) => {
        patchPayloads.push(body);
        return {
          data: {
            ok: true,
            manifest: makeManifest({
              canUndo: true,
              canRedo: body.history_action === 'undo',
            }),
          },
        };
      }),
      cinemaSlidesToVideo: vi.fn(async (body) => {
        videoExports.push(body);
        return {
          data: {
            ok: true,
            mp4_path: 'slides/q4.mp4',
            subtitle_vtt_path: 'slides/q4.vtt',
          },
        };
      }),
      cinemaVideoSubtitles: vi.fn(async () => ({
        data: {
          ok: true,
          video_path: 'slides/q4.mp4',
          vtt_path: 'slides/q4.vtt',
          can_redub: true,
          cues: [
            { index: 1, page: 1, speaker: 'Host', start_s: 0.0, end_s: 3.5, text: 'Revenue grew 42% YoY.' },
            { index: 2, page: 2, speaker: 'Analyst', start_s: 3.5, end_s: 6.2, text: 'Ship in Q4.' },
          ],
        },
      })),
      cinemaVideoSubtitlesSave: vi.fn(async (body) => {
        subtitleSaves.push(body);
        return {
          data: {
            ok: true,
            subtitles: {
              ok: true,
              can_redub: true,
              cues: body.cues,
            },
          },
        };
      }),
    };

    const ctrl = createCinemaDirectorController({
      getConvId: () => 'conv-1',
      getApi: () => api,
      sendPrompt: () => {},
      fillPrompt: () => {},
      showToast: () => {},
    });
    ctrl.install(document);

    // Open Slide Studio (lazy dynamic import)
    document.getElementById('launchStudio')?.click();
    await vi.waitFor(() => {
      expect(document.getElementById('cinemaSlideStudioModal')).toBeTruthy();
      expect(document.querySelector('[data-studio-iframe]')).toBeTruthy();
    }, { timeout: 10000 });
    const modal = document.getElementById('cinemaSlideStudioModal')!;

    // Miniature preview iframes exist in the rail
    expect(modal.querySelectorAll('.slide-studio-thumb-iframe').length).toBe(2);

    // Flicker-free page switch: header & stage iframe node identity stays intact (no shell.innerHTML wipe)
    const headerBefore = modal.querySelector('.slide-studio-header');
    const iframeBefore = modal.querySelector('[data-studio-iframe]');
    modal.querySelector<HTMLButtonElement>('[data-studio-action="select-page"][data-page="2"]')?.click();
    expect(modal.querySelector('.slide-studio-header')).toBe(headerBefore);
    expect(modal.querySelector('[data-studio-iframe]')).toBe(iframeBefore);
    expect(modal.querySelector('[data-studio-page-counter]')?.textContent).toBe('2 / 2');

    // Switch back to page 1 and edit native chart + geometry bounds
    modal.querySelector<HTMLButtonElement>('[data-studio-action="select-page"][data-page="1"]')?.click();
    const thumb1Before = modal.querySelector<HTMLIFrameElement>('[data-thumb-page="1"] .slide-studio-thumb-iframe')!;
    const thumb2Before = modal.querySelector<HTMLIFrameElement>('[data-thumb-page="2"] .slide-studio-thumb-iframe')!;
    const thumb1SrcBefore = thumb1Before.src;
    const thumb2SrcBefore = thumb2Before.src;
    const chartTitle = modal.querySelector<HTMLInputElement>('[data-studio-chart-title]')!;
    chartTitle.value = 'FY26 Revenue';
    const chartSeries = modal.querySelector<HTMLTextAreaElement>('[data-studio-chart-series]')!;
    chartSeries.value = 'ARR: 15, 22, 34';
    const boundW = modal.querySelector<HTMLInputElement>('[data-studio-bound="w"]')!;
    boundW.value = '700';
    modal.querySelector<HTMLButtonElement>('[data-studio-action="save-page"]')?.click();
    await new Promise((r) => setTimeout(r, 20));
    expect(patchPayloads[0]).toMatchObject({
      page: 1,
      ops: [
        expect.objectContaining({ op: 'set_bounds', target: 'p1-chart', bounds: [80, 140, 700, 420] }),
        expect.objectContaining({
          op: 'set_chart',
          target: 'p1-chart',
          chart: expect.objectContaining({
            title: 'FY26 Revenue',
            series: [{ name: 'ARR', values: [15, 22, 34] }],
          }),
        }),
      ],
    });
    // Single-page save updates ONLY the edited slide's thumbnail iframe in-place without reloading sibling slides.
    expect(modal.querySelector('[data-thumb-page="1"] .slide-studio-thumb-iframe')).toBe(thumb1Before);
    expect(modal.querySelector('[data-thumb-page="2"] .slide-studio-thumb-iframe')).toBe(thumb2Before);
    expect(thumb1Before.src).not.toBe(thumb1SrcBefore);
    expect(thumb2Before.src).toBe(thumb2SrcBefore);

    // Select table element, add a row, edit cell, and save
    const elSelect = modal.querySelector<HTMLSelectElement>('[data-studio-el-select]')!;
    elSelect.value = 'p1-table';
    elSelect.dispatchEvent(new Event('change'));
    modal.querySelector<HTMLButtonElement>('[data-studio-action="table-add-row"]')?.click();
    const newCell = modal.querySelector<HTMLInputElement>('[data-table-r="2"][data-table-c="0"]')!;
    newCell.value = 'GM';
    modal.querySelector<HTMLButtonElement>('[data-studio-action="save-page"]')?.click();
    await new Promise((r) => setTimeout(r, 20));
    expect(patchPayloads[1]).toMatchObject({
      page: 1,
      ops: [expect.objectContaining({ op: 'set_table', target: 'p1-table' })],
    });

    // Add a new shape element, add a page, and Undo
    modal.querySelector<HTMLButtonElement>('[data-studio-action="add-el"][data-el-type="shape"]')?.click();
    await new Promise((r) => setTimeout(r, 20));
    expect(patchPayloads[2]).toMatchObject({ ops: [{ op: 'add_element', elementType: 'shape' }] });

    modal.querySelector<HTMLButtonElement>('[data-studio-action="add-page"]')?.click();
    await new Promise((r) => setTimeout(r, 20));
    expect(patchPayloads[3]).toMatchObject({ page_ops: [expect.objectContaining({ op: 'add_page' })] });

    modal.querySelector<HTMLButtonElement>('[data-studio-action="undo"]')?.click();
    await new Promise((r) => setTimeout(r, 20));
    expect(patchPayloads[4]).toMatchObject({ history_action: 'undo' });

    // One-click deterministic slides_to_video export -> automatically opens Video Theater with subtitle editor
    modal.querySelector<HTMLButtonElement>('[data-studio-action="to-narrated-video"]')?.click();
    await new Promise((r) => setTimeout(r, 40));
    expect(videoExports[0]).toMatchObject({ conv_id: 'conv-1', path: 'slides/q4.pptx', tts_backend: 'auto' });
    expect(document.getElementById('cinemaSlideStudioModal')).toBeNull();

    await vi.waitFor(() => {
      expect(document.getElementById('cinemaLightbox')).toBeTruthy();
      expect(document.querySelector('[data-cue-input="0"]')).toBeTruthy();
    });
    const theater = document.getElementById('cinemaLightbox')!;
    const cueInput = theater.querySelector<HTMLTextAreaElement>('[data-cue-input="0"]')!;
    expect(cueInput.value).toContain('Revenue grew 42%');
    cueInput.value = 'Revenue accelerated 45% YoY.';

    // Save subtitles + incremental re-dub
    theater.querySelector<HTMLButtonElement>('[data-theater-action="redub-subs"]')?.click();
    await new Promise((r) => setTimeout(r, 20));
    expect(subtitleSaves[0]).toMatchObject({
      conv_id: 'conv-1',
      path: 'slides/q4.mp4',
      redub: true,
    });
    ctrl.dispose();
  });

  it('preserves lit-html DOM identity & video elements across drawer refreshes, escapes XSS, cleans up on dispose, and dispatches cross-studio handoffs', async () => {
    setupDom();
    const openMediaSpy = vi.fn();
    const openPaperSpy = vi.fn();
    const xssTitle = '<img src=x onerror=alert(1)>';
    const xssCaption = '<script>alert(2)</script>';

    const api: CinemaApiFacade = {
      cinemaFileUrl: (cid, p) => `/api/v4/motion/cinema/file?conv_id=${encodeURIComponent(cid)}&path=${encodeURIComponent(p)}`,
      cinemaWorkspace: vi.fn(async () => ({
        data: {
          conv_id: 'conv-1',
          has_deliverables: true,
          artifacts: [
            {
              path: 'renders/hero.mp4',
              name: xssTitle,
              category: 'video',
              kind: 'video',
              subtitle_vtt_path: 'renders/hero.vtt',
            },
            {
              path: 'plates/keyframe.png',
              name: 'Keyframe 01',
              category: 'image',
              kind: 'image',
            },
            {
              path: 'reports/brief.pdf',
              name: xssCaption,
              category: 'document',
              kind: 'document',
            },
          ],
        },
      })),
      cinemaApproveQuote: vi.fn(async () => ({ ok: true })),
      cinemaSubmitTaste: vi.fn(async () => ({ ok: true })),
      cinemaSlidesManifest: vi.fn(async () => ({
        data: {
          ok: true,
          editable: true,
          title: xssTitle,
          width: 1280,
          height: 720,
          slide_count: 1,
          theme_preset: 'editorial_ink',
          pages: [
            {
              page: 1,
              title: xssTitle,
              layout: 'image_focus',
              notes: '',
              elements: [
                {
                  elementId: 'p1-img',
                  elementType: 'image',
                  image: {
                    src: '/api/v4/motion/cinema/file?conv_id=conv-1&path=plates/keyframe.png',
                    alt: 'Hero visual',
                  },
                },
              ],
            },
          ],
        },
      })),
      cinemaSlidesPageHtmlUrl: (cid, p, page, rev) =>
        `/api/v4/motion/cinema/slides/page-html?conv_id=${cid}&path=${encodeURIComponent(p)}&page=${page}&v=${rev || 1}`,
      cinemaSlidesPatch: vi.fn(async () => ({ data: { ok: true } })),
    };

    const ctrl = createCinemaDirectorController({
      getConvId: () => 'conv-1',
      getApi: () => api,
      sendPrompt: () => {},
      fillPrompt: () => {},
      showToast: () => {},
      openInMediaStudio: openMediaSpy,
      openInPaperReader: openPaperSpy,
    });
    ctrl.install(document);
    await ctrl.refresh('conv-1');

    // Open drawer and capture <video> node identity before second refresh.
    document.getElementById('cinemaDrawerToggleBtn')?.click();
    const drawer = document.getElementById('cinemaArtifactsDrawer')!;
    expect(drawer.classList.contains('open')).toBe(true);
    const videoElBefore = drawer.querySelector('video');
    expect(videoElBefore).toBeTruthy();

    // XSS regression: untrusted names render as escaped text with zero injected elements.
    expect(drawer.querySelector('script')).toBeNull();
    expect(drawer.querySelector('[onerror]')).toBeNull();
    expect(drawer.textContent).toContain(xssTitle);
    expect(drawer.textContent).toContain(xssCaption);

    // Refreshing workspace patches in place and preserves <video> playback DOM identity.
    await ctrl.refresh('conv-1');
    expect(drawer.querySelector('video')).toBe(videoElBefore);

    // Cross-studio handoff: Drawer image -> Media Studio
    drawer.querySelector<HTMLButtonElement>('[data-cinema-action="refine-in-media"][data-cinema-modality="image"]')?.click();
    expect(openMediaSpy).toHaveBeenCalledWith(expect.objectContaining({
      modality: 'image',
      assetUrl: expect.stringContaining('plates%2Fkeyframe.png'),
      name: 'Keyframe 01',
    }));

    // Cross-studio handoff: Drawer PDF -> Paper Reader
    drawer.querySelector<HTMLButtonElement>('[data-cinema-action="open-in-paper"]')?.click();
    expect(openPaperSpy).toHaveBeenCalledWith(
      expect.stringContaining('reports%2Fbrief.pdf'),
      xssCaption,
    );

    // Cross-studio handoff: Slide Studio image element -> Media Studio
    document.getElementById('launchStudio')?.click();
    await vi.waitFor(() => {
      expect(document.querySelector('[data-studio-action="refine-image-in-media"]')).toBeTruthy();
    }, { timeout: 10000 });
    const modal = document.getElementById('cinemaSlideStudioModal')!;
    expect(modal.querySelector('script')).toBeNull();
    expect(modal.querySelector('[onerror]')).toBeNull();
    modal.querySelector<HTMLButtonElement>('[data-studio-action="refine-image-in-media"]')?.click();
    expect(openMediaSpy).toHaveBeenCalledWith(expect.objectContaining({
      modality: 'image',
      assetUrl: '/api/v4/motion/cinema/file?conv_id=conv-1&path=plates/keyframe.png',
    }));
    expect(document.getElementById('cinemaSlideStudioModal')).toBeNull();

    // Controller dispose() detaches document click/keydown listeners cleanly.
    ctrl.dispose();
    drawer.classList.add('open');
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    expect(drawer.classList.contains('open')).toBe(true);
  });
});
