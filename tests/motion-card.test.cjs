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
  assert.ok(cDom.window.document.querySelector('[data-cinema-action="submit-intent"]'));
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
  const chips = dDom.window.document.querySelectorAll('[data-cinema-action="submit-intent"]');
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
  assert.ok(pDom.window.document.querySelector('[data-cinema-action="submit-intent"]'));
  pDom.window.close();

  // 3. slides_qa renders findings and auto-fix chip when issues are present
  const qaHtml = renderDeliv('slides_qa', {
    ok: false,
    out_path: 'deck.pptx',
    pptx_qa: { ok: false, slide_count: 6, issues: ['Slide 3 text overflow'] },
  });
  const qaDom = new JSDOM(qaHtml);
  assert.match(qaDom.window.document.body.textContent, /Slide 3 text overflow/);
  assert.ok(qaDom.window.document.querySelector('[data-cinema-action="submit-intent"]'));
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
  const handoffs = Array.from(rDom.window.document.querySelectorAll('[data-cinema-action="submit-intent"]'))
    .map((el) => el.textContent);
  assert.ok(handoffs.some((t) => t.includes('PPT')));
  assert.ok(handoffs.some((t) => t.includes('短片')));
  rDom.window.close();

  // 5. Editable PPTX card renders Slide Deck Studio triggers, slide outline mini-cards, palette swatches, and PPT-to-Video handoff
  const studioDeckHtml = renderDeliv('produce_slides', {
    ok: true,
    editable: true,
    out_path: 'slides/launch.pptx',
    page_count: 3,
    theme_preset: 'midnight_tech',
    theme_colors: { bg: '#0b1020', surface: '#151c33', accent: '#38bdf8', ink: '#f8fafc' },
    total_editable_elements: 14,
    native_charts: 1,
    native_tables: 1,
    motion_enabled_pages: 2,
    pages_outline: [
      { page: 1, title: 'Cover Title', layout: 'cover', element_count: 3, has_notes: true },
      { page: 2, title: 'KPI Metrics', layout: 'kpi_grid', element_count: 6, has_notes: true },
    ],
    pptx_qa: { ok: true, slide_count: 3, issues: [] },
  });
  const sDom = new JSDOM(studioDeckHtml);
  const studioBtn = sDom.window.document.querySelector('[data-cinema-action="open-slide-studio"][data-slide-page="1"]');
  assert.ok(studioBtn);
  assert.equal(studioBtn.dataset.deckPath, 'slides/launch.pptx');
  assert.ok(sDom.window.document.querySelector('[data-cinema-action="open-slide-studio"][data-slide-page="2"]'));
  assert.ok(sDom.window.document.querySelectorAll('.slides-swatch-dot').length >= 3);
  assert.match(sDom.window.document.body.textContent, /14 可编辑元素/);
  assert.match(sDom.window.document.body.textContent, /1 原生图表/);
  assert.match(sDom.window.document.body.textContent, /转为配音视频/);
  sDom.window.close();

  // 6. slides_plan renders curated theme preset selector chips
  const richPlanHtml = renderDeliv('slides_plan', {
    ok: true,
    topic: 'Product Launch',
    page_count: 6,
    theme_presets: [
      { id: 'editorial_ink', name: 'Editorial Ink', colors: { bg: '#faf9f5', accent: '#d97706', ink: '#18181b' } },
      { id: 'midnight_tech', name: 'Midnight Tech', colors: { bg: '#0b1020', accent: '#38bdf8', ink: '#f8fafc' } },
    ],
  });
  const rpDom = new JSDOM(richPlanHtml);
  const presetChips = rpDom.window.document.querySelectorAll('.slides-theme-chip');
  assert.equal(presetChips.length, 2);
  assert.equal(presetChips[1].dataset.cinemaIntent, 'slides.from_plan');
  assert.match(presetChips[1].dataset.cinemaParams, /midnight_tech/);
  rpDom.window.close();

  // 7. generate_speech renders inline audio player, timestamped cue list, subtitle download links, and A/V synthesis actions
  const speechHtml = renderDeliv('generate_speech', {
    ok: true,
    provider: 'openai',
    model: 'gpt-4o-mini-tts',
    voice: 'nova',
    segment_count: 2,
    total_duration_s: 6.4,
    recommended_total_frames_24fps: 154,
    cache_hits: 1,
    output_path: 'audio/narration.wav',
    vtt_path: 'audio/narration.vtt',
    srt_path: 'audio/narration.srt',
    audio_qa: { ok: true, rms_dbfs: -15.2, is_silent: false },
    timeline_cues: [
      { id: 's01', start_s: 0.0, end_s: 3.1, text: '欢迎来到产品发布会。' },
      { id: 's02', start_s: 3.4, end_s: 6.4, text: '全新架构提速三倍。' },
    ],
  });
  const spDom = new JSDOM(speechHtml);
  assert.match(spDom.window.document.querySelector('audio').getAttribute('src'), /narration\.wav/);
  assert.equal(spDom.window.document.querySelectorAll('.speech-cue-row').length, 2);
  assert.ok(spDom.window.document.querySelector('a[download="narration.vtt"]'));
  assert.ok(spDom.window.document.querySelector('a[download="narration.srt"]'));
  assert.match(spDom.window.document.body.textContent, /154f@24fps/);
  assert.match(spDom.window.document.body.textContent, /命中缓存/);
  spDom.window.close();

  // 8. cinema_mux_av renders <video><track kind="subtitles"> + Theater button + A/V QA pills + ducked buses
  const muxHtml = renderDeliv('cinema_mux_av', {
    ok: true,
    output_path: 'renders/final_av.mp4',
    subtitle_vtt_path: 'renders/final_av.vtt',
    av_qa: { ok: true, has_audio: true, audio_codec: 'aac', audio_sample_rate: 48000, sync_delta_s: 0.015 },
    audio_qa: { ok: true, rms_dbfs: -14.0, is_silent: false, ducked_buses: ['bgm<-voice(-10.0dB)'] },
  });
  const mDom = new JSDOM(muxHtml);
  const track = mDom.window.document.querySelector('video track[kind="subtitles"]');
  assert.ok(track);
  assert.match(track.getAttribute('src'), /final_av\.vtt/);
  assert.ok(mDom.window.document.querySelector('[data-cinema-action="zoom-video"]'));
  assert.match(mDom.window.document.body.textContent, /含音轨 AAC · 48kHz/);
  assert.match(mDom.window.document.body.textContent, /自动闪避/);
  mDom.window.close();

  // 9. Silent cut-list video surfaces one-click narration+BGM prompt
  const silentHtml = renderDeliv('cinema_render_cutlist', {
    ok: true,
    version: 1,
    output_path: 'renders/silent.mp4',
    av_qa: { ok: true, has_audio: false },
  });
  const siDom = new JSDOM(silentHtml);
  assert.match(siDom.window.document.body.textContent, /无音轨/);
  assert.match(siDom.window.document.body.textContent, /添加旁白配音与闪避配乐/);
  siDom.window.close();

  // 10. slides_to_video renders inline video + subtitles, contact sheet, LUFS/TrueType/zero-cost pills & incremental cache stats
  const narrDeckHtml = renderDeliv('slides_to_video', {
    ok: true,
    slide_count: 6,
    duration_s: 28.4,
    tts_backend: 'local_espeak',
    budget_mode: 'zero_cost_local',
    typography_engine: 'chromium_truetype_vector',
    mp4_path: 'slides/q4_narrated.mp4',
    subtitle_vtt_path: 'slides/q4_narrated.vtt',
    subtitle_srt_path: 'slides/q4_narrated.srt',
    contact_sheet: 'slides/q4_narrated.contact_sheet.jpg',
    cache: { frame_hits: 6, audio_hits: 5 },
    av_qa: { ok: true, has_audio: true, audio_codec: 'aac', audio_sample_rate: 48000, sync_delta_s: 0.012 },
    audio_qa: { ok: true, integrated_lufs: -14.1, is_silent: false, ducked_buses: ['bgm<-voice(-10.0dB)'] },
  });
  const ndDom = new JSDOM(narrDeckHtml);
  const ndVideoBtn = ndDom.window.document.querySelector('[data-cinema-action="zoom-video"]');
  assert.ok(ndVideoBtn);
  assert.equal(ndVideoBtn.dataset.videoPath, 'slides/q4_narrated.mp4');
  assert.ok(ndDom.window.document.querySelector('a[download="q4_narrated.srt"]'));
  assert.ok(ndDom.window.document.querySelector('img[data-cinema-action="zoom"]'));
  assert.match(ndDom.window.document.body.textContent, /-14\.1 LUFS/);
  assert.match(ndDom.window.document.body.textContent, /TrueType 矢量字幕/);
  assert.match(ndDom.window.document.body.textContent, /零成本本地/);
  assert.match(ndDom.window.document.body.textContent, /frames 6\/6 · audio 5\/6/);
  ndDom.window.close();

  // 11. slides_qa renders deck contact sheet zoom & revert_slides renders restored PPTX deliverable card
  const qaSheetHtml = renderDeliv('slides_qa', {
    ok: true,
    out_path: 'slides/q4.pptx',
    editable: true,
    contact_sheet: 'slides/q4.contact_sheet.jpg',
    pptx_qa: { ok: true, slide_count: 6, issues: [] },
  });
  const qsDom = new JSDOM(qaSheetHtml);
  assert.match(qsDom.window.document.querySelector('img[data-cinema-action="zoom"]').getAttribute('src'), /contact_sheet\.jpg/);
  qsDom.window.close();

  const revHtml = renderDeliv('revert_slides', {
    ok: true,
    version: 3,
    out_path: 'slides/q4.pptx',
    slide_count: 6,
  });
  const rvDom = new JSDOM(revHtml);
  assert.ok(rvDom.window.document.querySelector('[data-cinema-action="open-slide-studio"]'));
  assert.match(rvDom.window.document.body.textContent, /v3/);
  rvDom.window.close();
});
