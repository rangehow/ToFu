/** Model-picker contracts: canonical projection, linear search, fresh preference and disposed/stale action fencing. */
const test = require('node:test'), assert = require('node:assert/strict');
const fs = require('node:fs'), os = require('node:os'), path = require('node:path');
const { execFileSync } = require('node:child_process'), { JSDOM } = require('jsdom');
const root = path.resolve(__dirname, '..'), temp = fs.mkdtempSync(path.join(os.tmpdir(), 'tofu-model-picker-'));
const built = path.join(temp, 'owners.cjs');
execFileSync(process.execPath, [path.join(root, 'scripts/vite_test_bundle.mjs'), '--bundle', '--format=cjs', '--platform=node',
  '--loader=ts', '--sourcefile=owners.ts', `--outfile=${built}`], { cwd: root, input: [
  'frontend/src/application-shell/model-picker/index.ts', 'frontend/src/application-shell/model-picker/filter.ts',
  'frontend/src/core/model-display-fold.ts',
].map(p => `export * from ${JSON.stringify(path.join(root, p))};`).join('\n'), stdio: ['pipe', 'pipe', 'pipe'] });
const { createModelPicker, projectModelPickerCatalog, createModelPickerFilter, modelDisplayUnits } = require(built);
test.after(() => fs.rmSync(temp, { recursive: true, force: true }));
function fixture(domOptions) {
  const dom = new JSDOM('<body><div id="presetWrapper"><button id="presetToggle">Model</button><div id="presetDropdown"><div id="presetDropdownSearch">'
    + '<input id="presetDropdownSearchInput"></div><div id="presetDropdownList"></div><footer id="thinkingDepthSection">Depth</footer></div></div></body>', domOptions);
  const w = dom.window, d = w.document, picks = []; let selection = { modelId: 'a', preferredProviderId: '', modelRef: null };
  const ports = { window: w, document: d, list: d.getElementById('presetDropdownList'), selection: () => selection, hiddenModels: () => new Set(), isChatModel: () => true,
    groupKey: model => model.creator_id || 'group', groupLabel: (key, model) => model.creator_name || key,
    compare: (a, b) => String(a.model_id || a).localeCompare(String(b.model_id || b)), fold: modelDisplayUnits,
    recentIds: () => [], shortName: id => id, brand: () => 'generic', icon: () => '', text: key => key,
    select: model => { picks.push(model); selection = { modelId: model.model_id, preferredProviderId: model.provider_id || '',
      modelRef: model.pending_identity ? { provider_id: model.provider_id, offering_id: model.offering_id }
        : model.routing_v2 ? { creator_id: model.creator_id, model_id: model.model_id } : null }; }, openSettings() {} };
  return { dom, w, d, picks, ports, setSelection: value => { selection = value; } };
}
const v2 = creator => ({ model_id: 'a', creator_id: creator, creator_name: creator, routing_v2: true, provider_options: [
  { provider_id: 'p1', provider_name: 'Provider One', offering_id: 'o1' },
  { provider_id: 'p2', provider_name: 'Provider Two', offering_id: 'o2' },
] });

test('composer model trigger reflects menu visibility and regains focus on Escape', () => {
  const f = fixture();
  const picker = createModelPicker(f.ports);
  const trigger = f.d.getElementById('presetToggle');
  const search = f.d.getElementById('presetDropdownSearchInput');
  try {
    picker.toggle(new f.w.Event('click'));
    assert.equal(trigger.getAttribute('aria-expanded'), 'true');
    search.focus();
    search.dispatchEvent(new f.w.KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
    assert.equal(trigger.getAttribute('aria-expanded'), 'false');
    assert.equal(f.d.activeElement, trigger);
  } finally {
    picker.destroy();
    f.dom.window.close();
  }
});

test('canonical projection unions capability metadata once and preserves distinct creator/model identities and pending offerings', () => {
  const value = { contract_version: 'tofu.model-routing/v2', creators: [{ creator_id: 'c1', name: 'Creator' }],
    models: [{ creator_id: 'c1', model_id: 'a' }, { creator_id: 'c2', model_id: 'a' }],
    providers: [{ provider_id: 'p', name: 'Provider' }], provider_accesses: [{ provider_access_id: 'access', provider_id: 'p', enabled: true }],
    offerings: [
      { offering_id: 'one', provider_access_id: 'access', enabled: true, identity_state: 'confirmed', model: { creator_id: 'c1', model_id: 'a' }, capabilities: ['thinking'] },
      { offering_id: 'two', provider_access_id: 'access', enabled: true, identity_state: 'confirmed', model: { creator_id: 'c1', model_id: 'a' }, capabilities: ['chat', 'thinking'] },
      { offering_id: 'three', provider_access_id: 'access', enabled: true, identity_state: 'confirmed', model: { creator_id: 'c2', model_id: 'a' }, capabilities: ['chat'] },
      { offering_id: 'pending', provider_access_id: 'access', enabled: true, identity_state: 'pending_identity', pending_model_id: 'draft', capabilities: [] },
      { offering_id: 'stale', provider_access_id: 'access', enabled: true, stale: true, identity_state: 'pending_identity', pending_model_id: 'old', capabilities: [] },
      { offering_id: 'unsupplied', provider_access_id: 'access', enabled: true, identity_state: 'pending_identity', pending_model_id: 'missing', capabilities: [] },
    ], deployments: ['one', 'two', 'three', 'pending', 'stale'].map(offering_id => ({ offering_id })) };
  const before = JSON.stringify(value), rows = projectModelPickerCatalog(value);
  assert.equal(JSON.stringify(value), before); assert.equal(rows.length, 3);
  assert.deepEqual(rows[0].capabilities, ['chat', 'thinking']); assert.equal(rows[0].provider_options.length, 2);
  assert.equal(rows[1].creator_id, 'c2'); assert.equal(rows[2].pending_identity, true); assert.equal(rows[2].offering_id, 'pending');
  assert.deepEqual(projectModelPickerCatalog(null), []); assert.deepEqual(projectModelPickerCatalog({ contract_version: 'other' }), []);
});

test('server route verdict is visible on the exact model and provider, without rewriting selection', () => {
  const f = fixture(), picker = createModelPicker(f.ports);
  const doc = { contract_version: 'tofu.model-routing/v2',
    models: [{ creator_id: 'c', model_id: 'a' }],
    providers: [{ provider_id: 'p1', name: 'One' }, { provider_id: 'p2', name: 'Two' }],
    provider_accesses: ['p1', 'p2'].map(id => ({ provider_access_id: id, provider_id: id, enabled: true })),
    offerings: ['p1', 'p2'].map(id => ({ offering_id: id, provider_access_id: id, enabled: true,
      identity_state: 'confirmed', model: { creator_id: 'c', model_id: 'a' }, capabilities: ['text'] })),
    deployments: ['p1', 'p2'].map(offering_id => ({ offering_id })),
  };
  const statuses = (auto, other) => [['', auto], ['p1', 'no_route'], ['p2', other]].map(([provider_id, availability]) => ({
    creator_id: 'c', model_id: 'a', offering_id: '', provider_id, availability,
  }));
  picker.populate(projectModelPickerCatalog(doc, statuses('no_route', 'no_route')));
  picker.toggle(new f.w.Event('click'));
  let row = f.d.querySelector('.preset-dropdown-item');
  assert.match(row.textContent, /mobile\.depthUnavailable/);
  assert.ok(row.classList.contains('active'));
  assert.deepEqual(f.picks, []);
  picker.populate(projectModelPickerCatalog(doc, statuses('available', 'available')));
  row = f.d.querySelector('.preset-dropdown-item');
  assert.doesNotMatch(row.textContent, /mobile\.depthUnavailable/);
  row.querySelector('.ps-dd-provider-chip').click();
  const [, blocked, available] = f.d.querySelectorAll('.ps-dd-provider-menu-item');
  assert.match(blocked.textContent, /One · mobile\.depthUnavailable/);
  assert.equal(available.textContent, 'Two');
  available.click(); assert.equal(f.picks[0].provider_id, 'p2');
  picker.destroy(); f.dom.window.close();
});

test('provider reopening reads the latest preference; keyboard dismissal returns focus; same-name creators stay independent', () => {
  const f = fixture(), picker = createModelPicker(f.ports); picker.populate([v2('c1'), v2('c2')]); picker.toggle(new f.w.Event('click'));
  const rows = f.d.querySelectorAll('.preset-dropdown-item'), chip = rows[0].querySelector('.ps-dd-provider-chip');
  chip.click(); f.d.querySelectorAll('.ps-dd-provider-menu-item')[2].click(); assert.equal(f.picks[0].provider_id, 'p2');
  assert.equal(rows[0].querySelector('.ps-dd-provider-chip-label').textContent, 'Provider Two');
  assert.equal(rows[1].querySelector('.ps-dd-provider-chip-label').textContent, '自动服务商');
  assert.ok(rows[0].classList.contains('active')); assert.ok(!rows[1].classList.contains('active'));
  chip.click(); const selected = f.d.querySelector('.ps-dd-provider-menu-item.active');
  assert.equal(selected.textContent, 'Provider Two'); assert.ok(selected.querySelector('.ps-dd-provider-check svg')); assert.equal(f.d.activeElement, selected);
  selected.dispatchEvent(new f.w.KeyboardEvent('keydown', { key: 'Home', bubbles: true, cancelable: true }));
  assert.equal(f.d.activeElement, f.d.querySelector('.ps-dd-provider-menu-item'));
  f.d.activeElement.dispatchEvent(new f.w.KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
  assert.equal(f.d.getElementById('psProviderMenu'), null); assert.equal(f.d.activeElement, chip);
  picker.destroy(); f.dom.window.close();
});

test('every route kind names its one source in the chip label; only a multi-provider model gets a choice chip', () => {
  const f = fixture(), picker = createModelPicker(f.ports);
  const single = { ...v2('c1'), provider_options: [{ provider_id: 'p1', provider_name: 'Provider One', offering_id: 'o1' }] };
  const pending = { model_id: 'draft', routing_v2: true, pending_identity: true, provider_id: 'p2', provider_name: 'Provider Two', offering_id: 'o2' };
  const external = { model_id: 'ext', provider_name: 'Antigravity (CLI)', external_runtime: { runtime: 'acp', subscription: 'antigravity' } };
  picker.populate([single, pending, external]);
  picker.toggle(new f.w.Event('click'));
  const rows = [...f.d.querySelectorAll('.preset-dropdown-item')];
  assert.equal(rows.length, 3);
  for (const row of rows) assert.equal(row.querySelectorAll('.ps-dd-provider-chip-label').length, 1);
  const byValue = value => rows.find(row => row.dataset.value === value);
  assert.equal(byValue('a').querySelector('.ps-dd-provider-chip-label').textContent, 'Provider One');
  assert.equal(byValue('a').querySelector('button.ps-dd-provider-chip'), null);
  assert.equal(byValue('draft').querySelector('.ps-dd-provider-chip-label').textContent, 'Provider Two');
  assert.equal(byValue('draft').querySelector('.ps-dd-provider-tag'), null);
  assert.equal(byValue('ext').querySelector('.ps-dd-provider-chip-label').textContent, 'Antigravity (CLI)');
  byValue('a').querySelector('.ps-dd-model-choice').click();
  assert.equal(f.picks[0].model_id, 'a');
  picker.destroy(); f.dom.window.close();
});

test('search remains linear with arbitrary section IDs; repeated queries visit no nodes and never interpolate selectors', () => {
  const f = fixture(), index = createModelPickerFilter(); const size = 1000, elements = [];
  for (let i = 0; i < size; i++) {
    const element = f.d.createElement('div'); elements.push(element); index.addRow({ element, section: `group"${i}`, haystack: `model ${i}` });
    index.addLabel(`group"${i}`, f.d.createElement('div'));
  }
  assert.equal(index.apply('999'), size); assert.equal(index.firstVisible(), elements[999]); assert.equal(elements[0].style.display, 'none'); assert.equal(index.apply('999'), 0);
  assert.equal(index.apply(''), size); f.dom.window.close();
});

test('render indices preserve folds, recents-independent selection, footer and prototype-like IDs; stale rows cannot select', () => {
  const f = fixture(); f.setSelection({ modelId: 'mirror', preferredProviderId: '', modelRef: null });
  f.ports.groupKey = () => '__proto__';
  const picker = createModelPicker(f.ports); picker.populate([
    { model_id: 'a', fold_group: 'alias', fold_canonical: 'a' }, { model_id: 'mirror', fold_group: 'alias', fold_canonical: 'a' },
  ]);
  picker.toggle(new f.w.Event('click'));
  const old = f.d.querySelector('.ps-dd-model-choice');
  assert.equal(f.d.getElementById('thinkingDepthSection').textContent, 'Depth');
  const sub = f.d.querySelector('.ps-dd-sub'), badge = f.d.querySelector('.ps-dd-fold-badge');
  assert.ok(sub.classList.contains('open')); assert.equal(badge.tagName, 'BUTTON'); assert.equal(badge.getAttribute('aria-expanded'), 'true');
  badge.click(); assert.ok(!sub.classList.contains('open'));
  picker.filter('mirror'); assert.ok(sub.classList.contains('search-open')); assert.equal(badge.getAttribute('aria-expanded'), 'true');
  picker.filter(''); assert.ok(!sub.classList.contains('search-open')); assert.ok(!sub.classList.contains('open'));
  picker.populate([v2('current')]); old.click(); assert.equal(f.picks.length, 0);
  const current = f.d.querySelector('.ps-dd-model-choice'); picker.destroy(); current.click(); assert.equal(f.picks.length, 0);
  f.dom.window.close();
});

test('rerendered search uses its current index, handles Enter/Escape, and repeated toggles add no delayed close work', () => {
  const f = fixture(), picker = createModelPicker(f.ports); picker.populate([{ model_id: 'old' }]);
  picker.populate([{ model_id: 'new' }]); picker.toggle(new f.w.Event('click')); const search = f.d.getElementById('presetDropdownSearchInput');
  search.value = 'new'; search.dispatchEvent(new f.w.Event('input', { bubbles: true }));
  search.dispatchEvent(new f.w.KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true })); assert.equal(f.picks[0].model_id, 'new');
  picker.close();
  const event = { stopPropagation() {} }; for (let i = 0; i < 100; i++) picker.toggle(event);
  picker.toggle(event); search.dispatchEvent(new f.w.KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
  assert.ok(f.d.getElementById('presetWrapper').classList.contains('open')); assert.equal(search.value, '');
  search.dispatchEvent(new f.w.KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
  assert.ok(!f.d.getElementById('presetWrapper').classList.contains('open')); picker.destroy(); f.dom.window.close();
});

test('unchanged selection skips repaint and an unavailable preference keeps intent while giving the popup keyboard focus', () => {
  const f = fixture(), picker = createModelPicker(f.ports);
  f.setSelection({ modelId: 'a', preferredProviderId: 'removed-provider', modelRef: { creator_id: 'c', model_id: 'a' } });
  picker.populate([v2('c')]);
  picker.toggle(new f.w.Event('click'));
  let writes = 0; const item = f.d.querySelector('.preset-dropdown-item'), toggle = item.classList.toggle.bind(item.classList);
  item.classList.toggle = (...args) => { writes++; return toggle(...args); };
  for (let i = 0; i < 100; i++) picker.refreshSelection(); assert.equal(writes, 0);
  item.querySelector('.ps-dd-provider-chip').click();
  assert.equal(f.d.activeElement, f.d.querySelector('.ps-dd-provider-menu-item'));
  assert.equal(f.ports.selection().preferredProviderId, 'removed-provider');
  assert.equal(f.d.querySelectorAll('.ps-dd-provider-menu-item[aria-selected="true"]').length, 0);
  picker.destroy(); f.dom.window.close();
});

test('multiple offerings from one provider produce one actionable preference and one selected option', () => {
  const f = fixture(), model = v2('c'); model.provider_options.push({ provider_id: 'p1', provider_name: 'Another access', offering_id: 'other' });
  f.setSelection({ modelId: 'a', preferredProviderId: 'p1', modelRef: { creator_id: 'c', model_id: 'a' } });
  const picker = createModelPicker(f.ports); picker.populate([model]); picker.toggle(new f.w.Event('click')); f.d.querySelector('.ps-dd-provider-chip').click();
  assert.equal(f.d.querySelectorAll('.ps-dd-provider-menu-item').length, 3);
  assert.equal(f.d.querySelectorAll('.ps-dd-provider-menu-item[aria-selected="true"]').length, 1);
  assert.equal(f.d.querySelector('.ps-dd-provider-menu-item.active').textContent, 'Provider One');
  picker.destroy(); f.dom.window.close();
});

test('creator IDs cannot collide with pending or recent display sections', () => {
  const f = fixture(); f.ports.groupKey = model => model.pending_identity ? '__pending_identity__' : model.creator_id;
  const picker = createModelPicker(f.ports);
  picker.populate([v2('__pending_identity__'), { model_id: 'quarantined-only', provider_id: 'p1', offering_id: 'draft', routing_v2: true, pending_identity: true }]);
  picker.toggle(new f.w.Event('click'));
  assert.equal(f.d.querySelectorAll('.ps-dd-section-label').length, 2);
  const sections = [...f.d.querySelectorAll('.preset-dropdown-item')].map(row => row.dataset.section);
  assert.notEqual(sections[0], sections[1]); picker.filter('quarantined-only');
  assert.equal(f.d.querySelectorAll('.ps-dd-section-label[style="display: none;"]').length, 1);
  f.ports.recentIds = () => ['favorite'];
  picker.populate([{ ...v2('__recent'), model_id: 'favorite' }, ...Array.from({ length: 8 }, (_, i) => ({ ...v2('other'), model_id: `other-${i}` }))]);
  const favorites = [...f.d.querySelectorAll('[data-value="favorite"]')];
  assert.equal(favorites.length, 2); assert.notEqual(favorites[0].dataset.section, favorites[1].dataset.section);
  picker.filter('favorite');
  assert.equal([...f.d.querySelectorAll('.ps-dd-section-label')].filter(label => label.style.display !== 'none').length, 2);
  picker.destroy(); f.dom.window.close();
});

test('failed provider installation removes popup and earlier listeners before returning the original failure', () => {
  const f = fixture(), picker = createModelPicker(f.ports); picker.populate([v2('c')]); picker.toggle(new f.w.Event('click'));
  const add = f.d.addEventListener.bind(f.d); f.d.addEventListener = (type, ...args) => { if (type === 'scroll') throw new Error('installation fault'); return add(type, ...args); };
  const errors = []; f.w.addEventListener('error', event => { errors.push(event.error); event.preventDefault(); });
  const chip = f.d.querySelector('.ps-dd-provider-chip'); chip.click();
  assert.equal(errors[0].message, 'installation fault'); assert.equal(chip.getAttribute('aria-expanded'), 'false'); assert.equal(f.d.getElementById('psProviderMenu'), null);
  f.d.addEventListener = add; chip.click(); assert.ok(f.d.getElementById('psProviderMenu')); picker.destroy();
  assert.equal(f.d.getElementById('psProviderMenu'), null); f.dom.window.close();
});

test('reopening rereads shared recents, keeps the current model and skips unchanged DOM rebuilds', () => {
  const f = fixture(); let recent = ['old', 'a'];
  f.ports.recentIds = () => recent;
  const picker = createModelPicker(f.ports);
  picker.populate([{ model_id: 'a' }, { model_id: 'old' }, { model_id: 'new' },
    ...Array.from({ length: 7 }, (_, i) => ({ model_id: `other-${i}` }))]);
  const recentRows = () => [...f.d.querySelectorAll('.preset-dropdown-item')]
    .filter(row => row.dataset.section === JSON.stringify(['recent']));
  const event = { stopPropagation() {} };
  picker.toggle(event);
  assert.deepEqual(recentRows().map(row => row.dataset.value), ['old', 'a']);
  const oldNode = recentRows()[0];
  picker.toggle(event); picker.toggle(event);
  assert.equal(recentRows()[0], oldNode);
  // Another conversation or tab changes the shared persistence while closed.
  picker.toggle(event);
  recent = ['new', 'a', 'unavailable'];
  picker.toggle(event);
  assert.deepEqual(recentRows().map(row => row.dataset.value), ['new', 'a']);
  assert.ok(recentRows()[1].classList.contains('active'));
  oldNode.click(); assert.equal(f.picks.length, 0);
  const newNode = recentRows()[0]; picker.toggle(event); picker.toggle(event);
  assert.equal(recentRows()[0], newNode);
  f.setSelection({ modelId: 'new', preferredProviderId: '', modelRef: null });
  picker.toggle(event); picker.toggle(event);
  assert.ok(newNode.classList.contains('active'));
  picker.destroy(); f.dom.window.close();
});

test('opening before a catalog arrives preserves the existing startup failure surface', () => {
  const f = fixture(); f.ports.list.textContent = 'retry loading';
  const picker = createModelPicker(f.ports);
  picker.toggle({ stopPropagation() {} });
  assert.equal(f.ports.list.textContent, 'retry loading');
  picker.destroy(); f.dom.window.close();
});

test('auto-focuses search on open, removes >10 threshold, and supports ArrowDown/ArrowUp/Home/End navigation', () => {
  const f = fixture();
  const picker = createModelPicker(f.ports);
  const searchWrap = f.d.getElementById('presetDropdownSearch');
  const search = f.d.getElementById('presetDropdownSearchInput');
  picker.populate([{ model_id: 'alpha' }, { model_id: 'beta' }, { model_id: 'gamma' }]);
  picker.toggle(new f.w.Event('click'));
  assert.equal(searchWrap.style.display, '');
  assert.equal(f.d.activeElement, search);
  const choices = [...f.d.querySelectorAll('.ps-dd-model-choice')];
  search.dispatchEvent(new f.w.KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true, cancelable: true }));
  assert.equal(f.d.activeElement, choices[0]);
  choices[0].dispatchEvent(new f.w.KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true, cancelable: true }));
  assert.equal(f.d.activeElement, choices[1]);
  choices[1].dispatchEvent(new f.w.KeyboardEvent('keydown', { key: 'ArrowUp', bubbles: true, cancelable: true }));
  assert.equal(f.d.activeElement, choices[0]);
  choices[0].dispatchEvent(new f.w.KeyboardEvent('keydown', { key: 'ArrowUp', bubbles: true, cancelable: true }));
  assert.equal(f.d.activeElement, search);
  picker.destroy(); f.dom.window.close();
});

test('0-model authoritative catalog renders actionable Connect Provider CTA instead of eternal loading', () => {
  const f = fixture();
  const settingsCalls = [];
  f.ports.openSettings = target => settingsCalls.push(target);
  const picker = createModelPicker(f.ports);
  picker.populate([], { loading: true });
  picker.toggle(new f.w.Event('click'));
  assert.ok(f.d.querySelector('.ps-dd-loading'));
  assert.equal(f.d.querySelector('.ps-dd-empty-cta'), null);
  picker.populate([], { loading: false });
  assert.equal(f.d.querySelector('.ps-dd-loading'), null);
  const cta = f.d.querySelector('.ps-dd-empty-cta');
  assert.ok(cta);
  cta.click();
  assert.deepEqual(settingsCalls, ['providers']);
  picker.destroy(); f.dom.window.close();
});

test('settings hint renders inline <b> emphasis as <strong> without exposing raw markup', () => {
  const f = fixture();
  f.ports.text = key => (key === 'msg.tooManyModels'
    ? 'Too many models? Hide unwanted ones in <b>Settings → Models</b>'
    : key);
  const picker = createModelPicker(f.ports);
  picker.populate([{ model_id: 'alpha' }]);
  picker.toggle(new f.w.Event('click'));
  const hint = f.d.querySelector('.ps-dd-hint');
  assert.ok(hint);
  assert.doesNotMatch(hint.textContent, /<\/?b>/i);
  assert.equal(hint.textContent, 'Too many models? Hide unwanted ones in Settings → Models');
  assert.equal(hint.querySelector('strong')?.textContent, 'Settings → Models');
  picker.destroy(); f.dom.window.close();
});

test('populate while closed defers DOM creation, updates trigger chrome from catalog, and coalesces repeated populates', () => {
  const f = fixture();
  const trigger = f.d.getElementById('presetToggle');
  trigger.innerHTML = '<span class="ps-label">Model</span><span class="ps-arrow"></span>';
  const labelEl = trigger.querySelector('.ps-label');
  let layoutReads = 0;
  Object.defineProperty(labelEl, 'clientWidth', { get() { layoutReads++; return 0; }, configurable: true });
  Object.defineProperty(labelEl, 'scrollWidth', { get() { layoutReads++; return 0; }, configurable: true });
  Object.defineProperty(f.d, 'hidden', { value: true, configurable: true });
  f.setSelection({ modelId: 'a', preferredProviderId: 'p2', modelRef: { creator_id: 'c1', model_id: 'a' } });
  const picker = createModelPicker(f.ports);
  const first = { ...v2('c1'), display_name: 'Model Alpha Config' };
  const second = { ...v2('c1'), display_name: 'Model Alpha Routed' };
  const extra = { model_id: 'b', creator_id: 'c2', creator_name: 'c2', display_name: 'Model Beta' };
  const event = { stopPropagation() {} };

  // First populate (e.g. applyConfig) while closed: zero rows rendered, trigger chrome resolved from catalog.
  picker.populate([first]);
  assert.equal(f.ports.list.querySelectorAll('.preset-dropdown-item').length, 0);
  assert.equal(f.ports.list.childElementCount, 0);
  assert.equal(trigger.title, 'Model Alpha Config · Provider Two');
  assert.equal(trigger.dataset.providerPinned, 'true');
  assert.equal(trigger.querySelector('.ps-provider')?.textContent, 'Provider Two');
  assert.equal(layoutReads, 0);

  // Second populate (e.g. applyRouting) while closed: still zero rows, trigger chrome updated to latest catalog.
  picker.populate([second, extra]);
  assert.equal(f.ports.list.querySelectorAll('.preset-dropdown-item').length, 0);
  assert.equal(trigger.title, 'Model Alpha Routed · Provider Two');

  // Selection change while closed still updates trigger chrome without rendering rows.
  f.setSelection({ modelId: 'b', preferredProviderId: '', modelRef: null });
  picker.refreshSelection();
  assert.equal(f.ports.list.querySelectorAll('.preset-dropdown-item').length, 0);
  assert.equal(trigger.title, 'Model Beta');
  assert.equal(trigger.dataset.providerPinned, undefined);
  assert.equal(trigger.querySelector('.ps-provider')?.hidden, true);

  // Opening once materializes the latest catalog with selection intact.
  picker.toggle(event);
  const rows = [...f.ports.list.querySelectorAll('.preset-dropdown-item')];
  assert.equal(rows.length, 2);
  assert.equal(rows.find(r => r.dataset.value === 'b')?.classList.contains('active'), true);

  // Closing and repopulating clears stale DOM and fences old row clicks.
  const staleChoice = rows[0].querySelector('.ps-dd-model-choice');
  picker.close();
  picker.populate([first]);
  assert.equal(f.ports.list.childElementCount, 0);
  staleChoice.click();
  assert.equal(f.picks.length, 0);

  picker.destroy(); f.dom.window.close();
});

test('populate preserves synchronous rendering when #presetWrapper is absent', () => {
  const dom = new JSDOM('<body><div id="standaloneList"></div></body>');
  const w = dom.window, d = w.document;
  const picker = createModelPicker({
    window: w, document: d, list: d.getElementById('standaloneList'),
    selection: () => ({ modelId: 'alpha', preferredProviderId: '', modelRef: null }),
    hiddenModels: () => new Set(), isChatModel: () => true,
    groupKey: () => 'g', groupLabel: () => 'G', recentIds: () => [],
    shortName: id => id, brand: () => 'generic', icon: () => '', text: k => k,
    select() {}, openSettings() {},
  });
  picker.populate([{ model_id: 'alpha' }]);
  assert.equal(d.querySelectorAll('#standaloneList .preset-dropdown-item').length, 1);
  picker.destroy(); dom.window.close();
});

test('setGroupMode while closed marks dirty without rendering and applies on open', () => {
  const f = fixture({ url: 'http://localhost/' });
  const picker = createModelPicker(f.ports);
  const event = { stopPropagation() {} };
  picker.populate([v2('c1')]);
  assert.equal(f.ports.list.childElementCount, 0);

  picker.setGroupMode('by_provider');
  assert.equal(picker.groupMode(), 'by_provider');
  assert.equal(f.w.localStorage.getItem('tofu_model_picker_group_mode'), 'by_provider');
  assert.equal(f.ports.list.childElementCount, 0);

  picker.toggle(event);
  const providerHeaders = [...f.ports.list.querySelectorAll('.ps-dd-section-label')].map(el => el.textContent);
  assert.equal(providerHeaders.length, 2);
  assert.match(providerHeaders[0], /Provider One/);

  // Closing and switching back while closed must not rebuild until reopened.
  const firstRowBefore = f.ports.list.querySelector('.preset-dropdown-item');
  picker.close();
  picker.setGroupMode('by_creator');
  assert.equal(f.ports.list.querySelector('.preset-dropdown-item'), firstRowBefore);
  picker.toggle(event);
  assert.notEqual(f.ports.list.querySelector('.preset-dropdown-item'), firstRowBefore);
  assert.equal(f.ports.list.querySelectorAll('.preset-dropdown-item').length, 1);

  picker.destroy(); f.dom.window.close();
});

test('showFailure(keepCatalog: false) clears catalog and defers retry button until open; populate clears failure state', () => {
  const f = fixture();
  const picker = createModelPicker(f.ports);
  const event = { stopPropagation() {} };
  let retries = 0;
  picker.populate([{ model_id: 'stale' }]);
  picker.showFailure({ keepCatalog: false, label: 'Retry', onRetry: () => { retries++; } });
  assert.equal(f.ports.list.childElementCount, 0);

  picker.toggle(event);
  const retry = f.ports.list.querySelector('button.ps-dd-loading[data-i18n="toolbar.retryLoadingModels"]');
  assert.ok(retry);
  assert.equal(retry.textContent, 'Retry');
  assert.equal(f.ports.list.querySelectorAll('.preset-dropdown-item').length, 0);
  retry.click();
  assert.equal(retries, 1);

  // Recovery while closed removes the retry button and materializes the fresh catalog on open.
  picker.close();
  picker.populate([{ model_id: 'fresh' }]);
  assert.equal(f.ports.list.querySelector('button.ps-dd-loading'), null);
  picker.toggle(event);
  assert.equal(f.ports.list.querySelectorAll('.preset-dropdown-item').length, 1);
  assert.equal(f.ports.list.querySelector('.preset-dropdown-item').dataset.value, 'fresh');

  picker.destroy(); f.dom.window.close();
});

test('showFailure(keepCatalog: true) retains cached rows alongside retry CTA across open and closed transitions', () => {
  const f = fixture();
  const picker = createModelPicker(f.ports);
  const event = { stopPropagation() {} };
  let retries = 0;
  picker.populate([{ model_id: 'cached' }]);
  picker.toggle(event);
  picker.close();

  // Failure while closed after rows were already rendered attaches the retry button on next open without duplicating it.
  picker.showFailure({ keepCatalog: true, onRetry: () => { retries++; } });
  assert.equal(f.ports.list.querySelector('button.ps-dd-loading'), null);
  picker.toggle(event);
  assert.equal(f.ports.list.querySelectorAll('.preset-dropdown-item').length, 1);
  const retry = f.ports.list.querySelector('button.ps-dd-loading[data-i18n="toolbar.retryLoadingModels"]');
  assert.ok(retry);
  assert.equal(retry.textContent, 'toolbar.retryLoadingModels');
  retry.click();
  assert.equal(retries, 1);

  // Reopening does not duplicate the retry button; populate() clears it cleanly.
  picker.close();
  picker.toggle(event);
  assert.equal(f.ports.list.querySelectorAll('button.ps-dd-loading').length, 1);
  picker.populate([{ model_id: 'updated' }]);
  assert.equal(f.ports.list.querySelector('button.ps-dd-loading'), null);
  assert.equal(f.ports.list.querySelector('.preset-dropdown-item').dataset.value, 'updated');

  picker.destroy(); f.dom.window.close();
});

test('collapsed alias and family folds defer child rows until expand or search while preserving counts and selection', () => {
  const f = fixture();
  f.setSelection({ modelId: 'a', preferredProviderId: '', modelRef: null });
  const picker = createModelPicker(f.ports);
  const event = { stopPropagation() {} };
  picker.populate([
    { model_id: 'a', fold_group: 'alias-a', fold_canonical: 'a' },
    { model_id: 'a-mirror', fold_group: 'alias-a', fold_canonical: 'a' },
    { model_id: 'fam-new', family: 'fam', family_primary: 'fam-new' },
    { model_id: 'fam-old', family: 'fam', family_primary: 'fam-new' },
  ]);
  picker.toggle(event);

  const subs = [...f.ports.list.querySelectorAll('.ps-dd-sub')];
  assert.equal(subs.length, 2);
  assert.equal(subs[0].childElementCount, 0);
  assert.equal(subs[1].childElementCount, 0);
  const badge = f.ports.list.querySelector('.ps-dd-fold-badge');
  const expander = f.ports.list.querySelector('.ps-dd-expander');
  assert.equal(badge.textContent, '×2');
  assert.equal(badge.getAttribute('aria-expanded'), 'false');
  assert.equal(expander.getAttribute('aria-expanded'), 'false');

  // Changing selection to a collapsed alias member and expanding builds it once with active state.
  f.setSelection({ modelId: 'a-mirror', preferredProviderId: '', modelRef: null });
  picker.refreshSelection();
  badge.click();
  assert.equal(subs[0].childElementCount, 1);
  assert.equal(subs[0].classList.contains('open'), true);
  assert.equal(badge.getAttribute('aria-expanded'), 'true');
  const mirrorRow = subs[0].querySelector('.preset-dropdown-item');
  assert.equal(mirrorRow.dataset.value, 'a-mirror');
  assert.equal(mirrorRow.classList.contains('active'), true);
  // Collapsing and re-expanding reuses the same materialized row node.
  badge.click();
  badge.click();
  assert.equal(subs[0].querySelector('.preset-dropdown-item'), mirrorRow);
  // Unrelated family fold stays unmaterialized until expanded or searched.
  assert.equal(subs[1].childElementCount, 0);

  // Searching materializes remaining collapsed folds and matches folded family member.
  picker.filter('fam-old');
  assert.equal(subs[1].childElementCount, 1);
  assert.equal(subs[1].classList.contains('search-open'), true);
  assert.equal(subs[1].querySelector('.preset-dropdown-item').dataset.value, 'fam-old');
  assert.equal(expander.getAttribute('aria-expanded'), 'true');

  picker.filter('');
  assert.equal(subs[1].classList.contains('search-open'), false);
  assert.equal(expander.getAttribute('aria-expanded'), 'false');

  // Stale fold control from a previous generation cannot materialize rows after repopulate.
  picker.populate([
    { model_id: 'x', fold_group: 'alias-x', fold_canonical: 'x' },
    { model_id: 'x-free', fold_group: 'alias-x', fold_canonical: 'x', free_tier: true },
  ]);
  const staleSub = f.ports.list.querySelector('.ps-dd-sub');
  const staleBadge = f.ports.list.querySelector('.ps-dd-fold-badge');
  assert.equal(staleSub.childElementCount, 0);
  // Quick filter materializes collapsed fold so a free folded member is shown.
  picker.setQuickFilter('free');
  assert.equal(staleSub.childElementCount, 1);
  assert.equal(staleSub.classList.contains('search-open'), true);
  assert.equal(staleBadge.getAttribute('aria-expanded'), 'true');
  picker.setQuickFilter('all');

  picker.populate([
    { model_id: 'y', fold_group: 'alias-y', fold_canonical: 'y' },
    { model_id: 'y-mirror', fold_group: 'alias-y', fold_canonical: 'y' },
  ]);
  const detachedSub = f.ports.list.querySelector('.ps-dd-sub');
  const detachedBadge = f.ports.list.querySelector('.ps-dd-fold-badge');
  picker.populate([{ model_id: 'z' }]);
  detachedBadge.click();
  assert.equal(detachedSub.childElementCount, 0);
  assert.equal(f.ports.list.querySelectorAll('.preset-dropdown-item').length, 1);

  picker.destroy(); f.dom.window.close();
});
