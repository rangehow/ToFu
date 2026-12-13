// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import { createCinemaDirectorController, type CinemaApiFacade } from './controller';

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

    const ctrl = createCinemaDirectorController({
      getConvId: () => 'conv-1',
      getApi: () => api,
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
    const lb = document.getElementById('cinemaLightbox')!;
    expect(lb).toBeTruthy();
    expect(lb.querySelector('video track[kind="subtitles"]')?.getAttribute('src')).toContain('demo.vtt');
    lb.querySelector<HTMLButtonElement>('[data-cinema-action="video-speed"][data-speed="1.5"]')?.click();
    expect(lb.querySelector<HTMLVideoElement>('video')?.playbackRate).toBe(1.5);
    lb.querySelector<HTMLButtonElement>('[data-cinema-action="close-lightbox"]')?.click();
    expect(document.getElementById('cinemaLightbox')).toBeNull();

    // Open Interactive Slide Deck Studio modal, edit text + notes, and switch theme preset
    document.getElementById('launchStudio')?.click();
    await new Promise((r) => setTimeout(r, 20));
    const modal = document.getElementById('cinemaSlideStudioModal')!;
    expect(modal).toBeTruthy();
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

    // Convert PPT notes to narrated video handoff
    modal.querySelector<HTMLButtonElement>('[data-studio-action="to-narrated-video"]')?.click();
    expect(document.getElementById('cinemaSlideStudioModal')).toBeNull();
    expect(sentPrompts[0]).toContain('slides/q4.pptx');
    expect(sentPrompts[0]).toContain('generate_speech');
  });
});
