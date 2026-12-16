/**
 * Verifies all 7 i18n locale catalogs cover every compaction reason, status,
 * strategy, layer, phase, and snapshot key with zero raw snake_case leaks
 * and zero parenthetical English trigger codes like `(window)` / `(force)`.
 */
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const REPO_ROOT = path.resolve(__dirname, '../..');
const LOCALES_DIR = path.join(REPO_ROOT, 'frontend/src/i18n/locales');
const LANGS = ['zh', 'en', 'ja', 'ko', 'de', 'fr', 'ru'];

function loadLocale(lang) {
  return JSON.parse(fs.readFileSync(path.join(LOCALES_DIR, `${lang}.json`), 'utf8'));
}

function placeholdersOf(text) {
  const out = new Set();
  for (const m of String(text).matchAll(/\{([A-Za-z0-9_]+)\}/g)) out.add(m[1]);
  return [...out].sort();
}

test('all 7 locales share 100% compaction key and placeholder parity', () => {
  const en = loadLocale('en');
  const compactionKeys = Object.keys(en).filter((k) => k.startsWith('compaction.') || k.startsWith('compactionViewer.'));
  assert.ok(compactionKeys.length >= 250, `expected >= 250 compaction keys, got ${compactionKeys.length}`);

  for (const lang of LANGS) {
    const loc = loadLocale(lang);
    for (const key of compactionKeys) {
      assert.equal(typeof loc[key], 'string', `${lang}.json missing ${key}`);
      assert.ok(loc[key].trim().length > 0, `${lang}.json has blank ${key}`);
      assert.deepEqual(
        placeholdersOf(loc[key]),
        placeholdersOf(en[key]),
        `${lang}.json placeholder mismatch for ${key}`,
      );
    }
  }
});

test('no locale leaks raw snake_case reason codes or parenthetical English trigger tags', () => {
  const snakeCase = /\b[a-z]+_[a-z0-9_]+\b/;
  const rawTriggerParen = /[（(](?:window|working_set|force|reactive|manual)[）)]/;

  for (const lang of LANGS) {
    const loc = loadLocale(lang);
    for (const [key, value] of Object.entries(loc)) {
      if (key.startsWith('compactionViewer.trigger.')) {
        assert.equal(
          rawTriggerParen.test(value),
          false,
          `${lang}.json ${key} leaks raw English trigger tag: ${value}`,
        );
      }
      if (
        key.startsWith('compaction.reason.')
        || key.startsWith('compaction.status.')
        || key.startsWith('compaction.strategy.')
        || key.startsWith('compaction.phase.')
        || key.startsWith('compaction.layer.')
        || key.startsWith('compaction.role.')
      ) {
        assert.equal(
          snakeCase.test(value),
          false,
          `${lang}.json ${key} leaks raw snake_case token: ${value}`,
        );
      }
    }
  }
});
