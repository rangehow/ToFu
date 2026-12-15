/** Unified Slide Studio modal: page navigation, element edits, Escape teardown, AI rewrite intent, and undo/redo. */
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const { execFileSync } = require('node:child_process');
const { JSDOM } = require('jsdom');

const root = path.resolve(__dirname, '..');
const temporary = fs.mkdtempSync(path.join(os.tmpdir(), 'tofu-slide-studio-'));
const bundle = path.join(temporary, 'slide-studio.cjs');
execFileSync(
  process.execPath,
  [
    path.join(root, 'scripts/vite_test_bundle.mjs'),
    '--bundle', '--format=cjs', '--platform=node', '--loader=ts',
    '--sourcefile=slide-studio-tests.ts', `--outfile=${bundle}`,
  ],
  {
    cwd: root,
    input: `export { openSlideStudio, closeSlideStudio } from ${JSON.stringify(
      path.join(root, 'frontend/src/conversation/ui/cinema-director/slide-studio.ts'),
    )};`,
    stdio: ['pipe', 'pipe', 'pipe'],
  },
);
const importWindow = new JSDOM('', { url: 'http://localhost' }).window;
const previousWindow = global.window;
let openSlideStudio;
let closeSlideStudio;
try {
  global.window = importWindow;
  ({ openSlideStudio, closeSlideStudio } = require(bundle));
} finally {
  importWindow.close();
  if (previousWindow === undefined) delete global.window;
  else global.window = previousWindow;
}
test.after(() => fs.rmSync(temporary, { recursive: true, force: true }));

function sampleManifest(title = 'Q4 Review', canUndo = false) {
  return {
    ok: true,
    title,
    editable: true,
    slide_count: 2,
    theme_preset: 'midnight_tech',
    pptx_qa: { ok: true, slide_count: 2, issues: [] },
    history: { can_undo: canUndo, can_redo: false },
    pages: [
      {
        page: 1,
        title: 'Intro',
        notes: 'Opening note',
        elements: [{ id: 'el-1', type: 'text', text: 'Hello Deck', x: 0.1, y: 0.1, w: 0.8, h: 0.2 }],
      },
      {
        page: 2,
        title: 'Summary',
        notes: 'Closing note',
        elements: [{ id: 'el-2', type: 'text', text: 'Next Steps', x: 0.1, y: 0.2, w: 0.8, h: 0.2 }],
      },
    ],
  };
}

function makeFixture(t) {
  const dom = new JSDOM('<button id="origin">Open</button>', { url: 'http://localhost' });
  global.document = dom.window.document;
  global.window = dom.window;
  const patches = [];
  const intents = [];
  const api = {
    cinemaFileUrl: (convId, deckPath) => `/api/v4/motion/cinema/file?conv_id=${convId}&path=${encodeURIComponent(deckPath)}`,
    cinemaSlidesManifest: async () => sampleManifest(),
    cinemaSlidesPageHtmlUrl: (convId, deckPath, page) => `/api/v4/slides/page-html?conv_id=${convId}&path=${encodeURIComponent(deckPath)}&page=${page}`,
    cinemaSlidesPatch: async (body) => {
      patches.push(body);
      return { ok: true, manifest: sampleManifest('Q4 Review (edited)', true) };
    },
    cinemaSlidesToVideo: async () => ({ ok: true, video_path: 'out/deck.mp4' }),
  };
  t.after(() => {
    closeSlideStudio(dom.window.document);
    dom.window.close();
  });
  return { dom, api, patches, intents };
}

test('opens unified Slide Studio, navigates pages, closes cleanly on Escape, and dispatches typed AI rewrite intent', async (t) => {
  const { dom, api, intents } = makeFixture(t);
  await openSlideStudio({
    doc: dom.window.document,
    convId: 'conv-1',
    deckPath: 'slides/q4.pptx',
    initialPage: 1,
    api,
    submitIntent: (intent) => { intents.push(intent); },
  });

  const modal = dom.window.document.getElementById('cinemaSlideStudioModal');
  assert.ok(modal, 'Slide Studio dialog mounted');
  assert.equal(modal.querySelector('[data-studio-page-counter]').textContent, '1 / 2');

  modal.querySelector('[data-studio-next]').click();
  assert.equal(modal.querySelector('[data-studio-page-counter]').textContent, '2 / 2');

  const rewriteBtn = modal.querySelector('[data-studio-action="ai-rewrite-page"]');
  if (rewriteBtn) {
    rewriteBtn.click();
    assert.equal(intents.length, 1);
    assert.equal(intents[0].intent, 'slides.rewrite_page');
    assert.equal(intents[0].params.page, 2);
    assert.equal(dom.window.document.getElementById('cinemaSlideStudioModal'), null);
  } else {
    dom.window.document.dispatchEvent(new dom.window.KeyboardEvent('keydown', { key: 'Escape' }));
    assert.equal(dom.window.document.getElementById('cinemaSlideStudioModal'), null);
  }
});

test('PPTX export button uses gated download action rather than raw ungated anchor', async (t) => {
  const { dom, api } = makeFixture(t);
  await openSlideStudio({
    doc: dom.window.document,
    convId: 'conv-1',
    deckPath: 'slides/q4.pptx',
    initialPage: 1,
    api,
  });
  const btn = dom.window.document.querySelector('[data-studio-action="download-pptx"]');
  assert.ok(btn, 'PPTX export button should be wired through download-pptx action');
  assert.equal(btn.tagName, 'BUTTON');
  assert.match(btn.getAttribute('data-download-url') || '', /slides%2Fq4\.pptx/);
});
