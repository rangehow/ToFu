/** Structured multimedia receipt outcomes, escaping and WorkUnit demand boundaries. */
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const { execFileSync } = require('node:child_process');
const { JSDOM } = require('jsdom');
const root = path.resolve(__dirname, '..');
const temporary = fs.mkdtempSync(path.join(os.tmpdir(), 'tofu-motion-card-'));
const bundle = path.join(temporary, 'card.cjs');
execFileSync(process.execPath, [path.join(root, 'scripts/vite_test_bundle.mjs'), '--bundle', '--format=cjs',
  '--platform=node', '--loader=ts', '--sourcefile=motion-tests.ts', `--outfile=${bundle}`], {
  cwd: root, input: `export { renderMotionCard } from ${JSON.stringify(path.join(root, 'frontend/src/conversation/ui/motion-card/index.ts'))};`,
  stdio: ['pipe', 'pipe', 'pipe'],
});
const { renderMotionCard } = require(bundle);
test.after(() => fs.rmSync(temporary, { recursive: true, force: true }));
function render(toolName, payload, extra = {}) {
  return renderMotionCard({ toolName, query: 'Handler call', roundNum: 7, toolContent: JSON.stringify(payload), ...extra },
    '<svg></svg>', '<span class="badge">accepted</span>', { text: (_, fallback) => fallback });
}
const text = html => {
  const dom = new JSDOM(html), result = dom.window.document.body.textContent;
  dom.window.close(); return result;
};

test('every supported tool has the correct human verb and source, including non-video production jobs', () => {
  const tools = ['motion_video_env_check', 'motion_video_storyboard_check', 'motion_video_check', 'motion_video_render',
    'motion_video_probe', 'motion_video_concat', 'motion_video_narrate', 'motion_video_mux', 'produce_video',
    'produce_report', 'produce_research', 'produce_slides', 'edit_slides', 'edit_video', 'patch_slides',
    'restyle_slides', 'revert_slides', 'revert_video'];
  for (const tool of tools) {
    const dom = new JSDOM(render(tool, { ok: true, output: 'artifact.mp4', changes: [], probe: { width: 1920, height: 1080 } }));
    const header = dom.window.document.querySelector('.ptool-text').textContent;
    assert.notEqual(header, tool); assert.notEqual(header, 'Handler call');
    assert.ok(dom.window.document.querySelector('.ptool-convmeta-why').textContent);
    const source = dom.window.document.querySelector('.ptool-convmeta-src').textContent;
    assert.equal(source, tool === 'produce_report' ? 'Report' : tool === 'produce_research' ? 'Research' : tool.includes('slides') ? 'Slides' : 'Video');
    dom.window.close();
  }
});

test('validation separates dependencies, gate errors, warnings, fixes and storyboard span', () => {
  const dependencies = text(render('motion_video_env_check', { ok: false, node: '/bin/node', chrome: null, issues: ['Missing chrome'] }));
  assert.match(dependencies, /missing dependencies/); assert.match(dependencies, /Missing chrome/); assert.match(dependencies, /not found/);
  const gates = text(render('motion_video_check', { ok: false, category: 'layout', elapsed: 0, gates: { lint: true, layout: false },
    errors: ['Overlap'], warnings: ['Small type'], fix_hints: ['Move title'] }));
  for (const value of ['gate failed', 'layout', '0s', 'Overlap', 'Small type', 'Move title']) assert.ok(gates.includes(value), value);
  assert.match(text(render('motion_video_storyboard_check', { span_s: [0, 15], errors: ['Gap'] })), /0s → 15s/);
});

test('media receipts preserve numeric zero, audio absence, duration and narration alignment/degradation', () => {
  const probe = text(render('motion_video_probe', { probe: { codec: 'h264', width: 1920, height: 1080, fps: 0, duration: 0, has_audio: false } }));
  for (const value of ['h264', '1920×1080', '0 fps', '0.00s', 'silent']) assert.ok(probe.includes(value), value);
  const narration = render('motion_video_narrate', { alignment: 'timeline.json', scenes: [{ scene_id: 'one', audio_duration: 2,
    target_duration: 3, srt_duration: 2, overflow: 1 }], overflow_total: 1 });
  assert.match(narration, /ptool-motion-scene-grew/); assert.match(text(narration), /audio 2.00s → scene 3.00s/);
  assert.match(text(render('motion_video_narrate', { degraded: true, detail: 'slot unavailable' })), /No TTS slot configured/);
  assert.match(text(render('motion_video_mux', { ok: true, output: 'final.mp4', duration: 0 })), /verified present/);
  assert.match(text(render('motion_video_render', { ok: false, category: 'timeout', detail: 'Killed render' })), /Killed render/);
});

test('slide patch and restyle rollback errors remain visible, while patch previews retain their existing bound and remainder', () => {
  const failed = text(render('patch_slides', { ok: false, errors: ['Invalid target', 'Layout regression'] }));
  assert.match(failed, /Invalid target/); assert.match(failed, /Layout regression/);
  const failedTheme = text(render('restyle_slides', { ok: false, errors: ['Unknown theme'], available_themes: ['calm', 'report'] }));
  assert.match(failedTheme, /Unknown theme/); assert.match(failedTheme, /calm, report/);
  const changes = Array.from({ length: 20 }, (_, n) => ({ op: 'set_text', target: `title-${n}`, before: 'before', after: 'after' }));
  const preview = render('patch_slides', { ok: true, changes });
  assert.match(preview, /title-11/); assert.doesNotMatch(preview, /title-12/); assert.match(preview, /\+8 more/);
  assert.match(text(render('revert_video', { ok: true, version: 0, scene_id: 'one', note: 'Snapshot restored' })), /v0/);
});

test('handler call and snippet fallback stay escaped, malformed JSON degrades without a parse exception', () => {
  const html = render('produce_slides', { ok: true, topic: '<script>bad()</script>', quality_hint: '<img onerror=bad()>' },
    { query: '<b>raw call</b>' });
  assert.doesNotMatch(html, /<script>|<img onerror=|<b>raw call/);
  assert.match(text(html), /<script>bad\(\)<\/script>/);
  const fallback = render('unknown-tool', {}, { toolContent: '{bad json', results: [{ snippet: '<b>fallback</b>' }] });
  assert.match(text(fallback), /<b>fallback<\/b>/);
  assert.equal(render('unknown-tool', {}, { query: '', results: [] }), '');
  assert.doesNotThrow(() => render('produce_video', {}, { toolContent: 'null' }));
  const narration = render('motion_video_narrate', { scenes: [{ scene_id: 'one', overflow: '<img src=x onerror=bad()>' }] });
  assert.doesNotMatch(narration, /<img src=x/);
  assert.match(text(narration), /<img src=x onerror=bad\(\)>/);
  const attribute = new JSDOM(render('produce_slides', { ok: true }, { roundNum: '7" onclick="bad()' }));
  assert.equal(attribute.window.document.querySelector('details').hasAttribute('onclick'), false);
  assert.equal(attribute.window.document.querySelector('details').dataset.rn, '7" onclick="bad()');
  attribute.window.close();
  const translated = renderMotionCard({ toolName: 'motion_video_narrate', roundNum: 1,
    toolContent: '{"scenes":[{"scene_id":"one"}]}' }, '', '', {
      text: (key, fallback) => key === 'motionRow.sceneDur' ? '<b>Literal caption</b>' : fallback,
    });
  assert.doesNotMatch(translated, /<b>Literal caption/);
  assert.match(text(translated), /<b>Literal caption<\/b>/);
});

test('WorkUnit demand is emitted only for a durable handle, never from a guessed payload task id', () => {
  let scans = 0;
  const ports = { text: (_, fallback) => fallback, scanWorkUnits: () => scans++ };
  const round = { toolName: 'produce_slides', roundNum: 5, toolContent: '{"ok":true,"task_id":"payload-only"}',
    results: [{ workUnitRef: { taskId: 'owner<&"', kind: 'slides-deck' } }] };
  const dom = new JSDOM(renderMotionCard(round, '', '', ports));
  assert.equal(dom.window.document.querySelector('[data-wu-task]').dataset.wuTask, 'owner<&"');
  assert.equal(scans, 1); dom.window.close();
  const html = renderMotionCard({ ...round, results: [] }, '', '', ports);
  assert.doesNotMatch(html, /data-wu-task|ptool-wu-live/); assert.equal(scans, 1);
});

test('cinema director, vision inspection, tasting and budget-quote receipts render metrics and escape untrusted text', () => {
  const quote = text(render('cinema_cost_quote', {
    ok: true,
    base_total_usd: 0.28,
    retry_ceiling_usd: 0.42,
    retry_multiplier: 1.5,
    budget_cap_usd: 1.0,
    quote_hash: 'abcdef1234567890fedcba',
    cheaper_alternatives: [{ for_model: 'openai/gpt-image-2', alternative: { creator_id: 'openai', model_id: 'gpt-image-1-mini', unit_price_usd: 0.011, unit: 'per_image' } }],
  }));
  for (const token of ['$0.2800 USD', '$0.4200 USD', 'abcdef1234567890', 'gpt-image-1-mini']) {
    assert.ok(quote.includes(token), token);
  }
  const tasteHtml = render('cinema_taste_summary', {
    ok: true,
    liked: 4,
    rejected: 2,
    neutral: 1,
    moving_like_rate: 0.85,
    static_like_rate: 0.25,
    liked_tags: [{ tag: 'clean_sky', count: 4 }],
    rejected_tags: [{ tag: '<script>clutter</script>', count: 2 }],
    director_guidance: ['Favor internal motion over static zoom stills.'],
  });
  assert.doesNotMatch(tasteHtml, /<script>clutter/);
  const taste = text(tasteHtml);
  for (const token of ['4 liked', 'moving 85%', 'clean_sky (4)', 'Favor internal motion']) {
    assert.ok(taste.includes(token), token);
  }
  const lock = text(render('cinema_lock_anchor', { ok: true, count: 6, raw_crest_iqr_pct: 4.2, locked_crest_iqr_pct: 0.0, low_confidence_plates: ['s04'] }));
  for (const token of ['6', '4.20%', '0.00%', 's04']) assert.ok(lock.includes(token), token);
  const clip = text(render('cinema_check_clip', { cadence: { status: 'drop_frame_judder', max_phase_ratio: 1.85, jump_frame_mod4: 2 }, max_crest_drift_pct: 0.4 }));
  for (const token of ['drop_frame_judder', '1.850', '0.40%']) assert.ok(clip.includes(token), token);
  const inspect = text(render('inspect_image', { source_width: 1920, source_height: 1080, output_width: 960, output_height: 540, anchor_y: 0.505, attached_for_vision: true }));
  for (const token of ['1920×1080', '960×540', '50.5%', 'attached to model context']) assert.ok(inspect.includes(token), token);
});

test('interactive cinema cards render inline media previews, approval bar, tasting grid and escape attributes', () => {
  const ports = {
    text: (_, fallback) => fallback,
    convId: () => 'conv-42',
    resolveCinemaFileUrl: (cid, p) => `/api/v4/motion/cinema/file?conv_id=${encodeURIComponent(cid)}&path=${encodeURIComponent(p)}`,
  };
  const renderCinema = (toolName, payload) =>
    renderMotionCard({ toolName, roundNum: 9, toolContent: JSON.stringify(payload) }, '<svg></svg>', '', ports);

  // 1. Quote approval bar renders editable cap + approve button + cheaper button
  const quoteHtml = renderCinema('cinema_cost_quote', {
    ok: true,
    base_total_usd: 0.28,
    retry_ceiling_usd: 0.42,
    budget_cap_usd: 0.80,
    quote_hash: 'hash_abc123',
    project_dir: '.tofu_cinema',
    cheaper_alternatives: [{ for_model: 'a', alternative: { creator_id: 'openai', model_id: 'mini', unit_price_usd: 0.01, unit: 'per_image' } }],
  });
  const qDom = new JSDOM(quoteHtml);
  const approveBtn = qDom.window.document.querySelector('[data-cinema-action="approve-quote"]');
  assert.ok(approveBtn);
  assert.equal(approveBtn.dataset.quoteHash, 'hash_abc123');
  assert.ok(qDom.window.document.querySelector('[data-cinema-action="use-cheaper"]'));
  assert.equal(qDom.window.document.querySelector('details').hasAttribute('open'), true);
  qDom.window.close();

  // 2. Cut-list render emits inline <video> player, zoomable contact sheet, and A/B compare quick action for v2+
  const cutHtml = renderCinema('cinema_render_cutlist', {
    ok: true,
    version: 2,
    shots: 6,
    total_frames: 240,
    duration_s: 10.0,
    output_path: 'renders/cut_v2.mp4',
    sheet_path: 'renders/sheet_v2.jpg',
  });
  const cDom = new JSDOM(cutHtml);
  assert.match(cDom.window.document.querySelector('video').getAttribute('src'), /conv_id=conv-42.*cut_v2\.mp4/);
  assert.match(cDom.window.document.querySelector('img[data-cinema-action="zoom"]').getAttribute('src'), /sheet_v2\.jpg/);
  assert.ok(cDom.window.document.querySelector('[data-cinema-action="quick-prompt"]'));
  cDom.window.close();

  // 3. Anchor lock emits interactive candidate tasting grid with safe attribute escaping
  const lockHtml = renderCinema('cinema_lock_anchor', {
    ok: true,
    count: 2,
    raw_crest_iqr_pct: 3.1,
    locked_crest_iqr_pct: 0.2,
    sheet_path: 'lock_sheet.jpg',
    records: {
      's01"<script>': { path: 'plates/s01.png', confidence: 0.92 },
    },
  });
  assert.doesNotMatch(lockHtml, /<script>/);
  const lDom = new JSDOM(lockHtml);
  assert.ok(lDom.window.document.querySelector('[data-cinema-taste-form]'));
  assert.ok(lDom.window.document.querySelector('[data-cinema-action="submit-taste"]'));
  assert.equal(lDom.window.document.querySelector('[data-cinema-plate]').dataset.cinemaPlate, 's01"<script>');
  lDom.window.close();

  // 4. Audio score renders inline <audio controls> player
  const scoreHtml = renderCinema('cinema_score_render', {
    ok: true,
    output_path: 'score/master.wav',
    measured_integrated_lufs: -14.1,
  });
  const aDom = new JSDOM(scoreHtml);
  assert.match(aDom.window.document.querySelector('audio').getAttribute('src'), /master\.wav/);
  aDom.window.close();
});

test('unified slides and report cards render download links, QA status, revision chips and cross-deliverable handoffs', () => {
  const ports = {
    text: (_, fallback) => fallback,
    convId: () => 'conv-99',
    resolveCinemaFileUrl: (cid, p) => `/api/v4/motion/cinema/file?conv_id=${encodeURIComponent(cid)}&path=${encodeURIComponent(p)}`,
  };
  const renderDeliv = (toolName, payload) =>
    renderMotionCard({ toolName, roundNum: 12, toolContent: JSON.stringify(payload) }, '<svg></svg>', '', ports);

  // 1. produce_slides with out_path renders PPTX download link, QA badge, and quick revision chips
  const deckHtml = renderDeliv('produce_slides', {
    ok: true,
    topic: 'Q4 Strategy',
    out_path: 'deliverables/q4_deck.pptx',
    slide_count: 8,
    pptx_qa: { ok: true, slide_count: 8, issues: [] },
  });
  const dDom = new JSDOM(deckHtml);
  assert.equal(dDom.window.document.querySelector('details').hasAttribute('open'), true);
  const dl = dDom.window.document.querySelector('a[download="q4_deck.pptx"]');
  assert.ok(dl);
  assert.match(dl.getAttribute('href'), /conv_id=conv-99.*q4_deck\.pptx/);
  const chips = dDom.window.document.querySelectorAll('[data-cinema-action="quick-prompt"]');
  assert.ok(chips.length >= 4);
  assert.match(dDom.window.document.body.textContent, /passed/);
  dDom.window.close();

  // 2. slides_plan renders slide outline and one-click generate button
  const planHtml = renderDeliv('slides_plan', {
    ok: true,
    topic: 'AI Roadmap',
    theme: 'editorial',
    slides: [{ title: 'Cover <script>x</script>' }, { title: 'Key Metrics' }],
  });
  assert.doesNotMatch(planHtml, /<script>x/);
  const pDom = new JSDOM(planHtml);
  assert.equal(pDom.window.document.querySelector('.ptool-convmeta-src').textContent, 'Slides');
  assert.match(pDom.window.document.body.textContent, /1\. Cover <script>x<\/script>/);
  assert.ok(pDom.window.document.querySelector('[data-cinema-action="quick-prompt"]'));
  pDom.window.close();

  // 3. slides_qa renders findings and auto-fix chip when issues are present
  const qaHtml = renderDeliv('slides_qa', {
    ok: false,
    out_path: 'deck.pptx',
    pptx_qa: { ok: false, slide_count: 6, issues: ['Slide 3 text overflow'] },
  });
  const qaDom = new JSDOM(qaHtml);
  assert.match(qaDom.window.document.body.textContent, /Slide 3 text overflow/);
  assert.ok(qaDom.window.document.querySelector('[data-cinema-action="quick-prompt"]'));
  qaDom.window.close();

  // 4. produce_report renders PDF download + cross-deliverable handoffs (PPT + Video)
  const reportHtml = renderDeliv('produce_report', {
    ok: true,
    topic: 'Market Analysis',
    out_path: 'reports/market_2026.pdf',
  });
  const rDom = new JSDOM(reportHtml);
  const pdfLink = rDom.window.document.querySelector('a[download="market_2026.pdf"]');
  assert.ok(pdfLink);
  assert.match(pdfLink.getAttribute('href'), /market_2026\.pdf/);
  const handoffs = Array.from(rDom.window.document.querySelectorAll('[data-cinema-action="quick-prompt"]'))
    .map((el) => el.textContent);
  assert.ok(handoffs.some((t) => t.includes('PPT')));
  assert.ok(handoffs.some((t) => t.includes('短片')));
  rDom.window.close();
});
