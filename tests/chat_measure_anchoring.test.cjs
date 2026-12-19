/** Sidebar-visible chat content anchors beside the pinned sidebar without stretching its readable measure. */
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const postcss = require('postcss');

const root = path.resolve(__dirname, '../frontend/src/styles/application');
const shellPolish = fs.readFileSync(path.join(root, '39-shell-polish.css'), 'utf8');
const shellNavigation = fs.readFileSync(path.join(root, '01-shell-navigation.css'), 'utf8');
const composed = fs.readFileSync(path.resolve(__dirname, '../static/styles.css'), 'utf8');

function declarations(media, selector) {
  const out = {};
  postcss.parse(shellPolish).walkAtRules('media', (atRule) => {
    if (atRule.params !== media) return;
    atRule.walkRules((rule) => {
      if (rule.selector !== selector) return;
      rule.walkDecls((decl) => { out[decl.prop] = decl.value; });
    });
  });
  return out;
}

const desktop = '(min-width: 1025px)';
const chat = 'body[data-workspace="chat"] .sidebar:not(.collapsed) ~ .main';

test('pinned sidebar anchors the reading grid and composer beside it while keeping the measure cap', () => {
  const grid = declarations(desktop, `${chat} .chat-inner`);
  assert.equal(grid['margin-left'], '0');
  assert.equal(grid['margin-right'], 'auto');

  const composer = declarations(desktop, `${chat} .input-inner`);
  assert.equal(composer['margin-left'], 'var(--space-6)');
  assert.equal(composer['margin-right'], 'auto');

  // Base grid keeps its centered fallback for the collapsed sidebar and other states.
  assert.match(shellNavigation, /\.chat-inner\{[^}]*margin:0 auto/);
});

test('welcome stack stays centered inside the anchored reading column', () => {
  const welcomeInput = declarations(
    desktop,
    `${chat} .chat-wrapper:has(#chatInner > .welcome) .input-inner`,
  );
  assert.match(welcomeInput['margin-left'], /^max\(var\(--space-6\), calc\(/);
  assert.match(welcomeInput['margin-left'], /--msg-measure/);
  assert.ok(!welcomeInput['margin-left'].includes('auto'));
});

test('composed stylesheet carries the scoped sidebar-visible rule', () => {
  assert.ok(composed.includes(
    'body[data-workspace=chat] .sidebar:not(.collapsed)~.main .chat-inner{margin-left:0;margin-right:auto}',
  ));
});
