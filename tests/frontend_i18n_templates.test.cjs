const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');

const templates = import('../scripts/i18n_html_templates.mjs');

test('i18n discovers standalone pages and their nested authored fragments', async (t) => {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'tofu-i18n-html-'));
  t.after(() => fs.rm(root, { recursive: true, force: true }));
  const relative = [
    'frontend/src/application-shell/standalone.html',
    'frontend/src/application-shell/fragments/menu.html',
    'frontend/src/settings-panels/auth.html',
    'static/settings_panels/published.html',
    'static/admin.html',
    'index.html',
  ];
  for (const file of [...relative, 'frontend/src/features/unused.ts']) {
    await fs.mkdir(path.join(root, path.dirname(file)), { recursive: true });
    await fs.writeFile(path.join(root, file), '<button data-i18n-aria-label="sample.label"/>');
  }
  const { frontendI18nHtmlFiles, i18nDataAttributes } = await templates;
  const found = await frontendI18nHtmlFiles(root);
  assert.deepEqual(found.map((file) => path.relative(root, file)).sort(), relative.sort());
  const source = await fs.readFile(path.join(root, relative[0]), 'utf8');
  assert.deepEqual(Array.from(source.matchAll(i18nDataAttributes), (match) => match[1]), ['sample.label']);
});
