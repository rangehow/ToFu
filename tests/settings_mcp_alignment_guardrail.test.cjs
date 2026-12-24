const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const ROOT = path.resolve(__dirname, '..');

function readText(relPath) {
  return fs.readFileSync(path.join(ROOT, relPath), 'utf8');
}

test('Settings -> MCP has zero Antigravity one-off prompt window while Subscription Login keeps Antigravity', () => {
  const srcMcpHtml = readText('frontend/src/settings-panels/mcp.html');
  const staticMcpHtml = readText('static/settings_panels/mcp.html');
  assert.doesNotMatch(srcMcpHtml, /mcpLocalAppAntigravity/);
  assert.doesNotMatch(staticMcpHtml, /mcpLocalAppAntigravity/);
  assert.doesNotMatch(srcMcpHtml, /Antigravity/i);
  assert.doesNotMatch(staticMcpHtml, /Antigravity/i);

  assert.equal(
    fs.existsSync(path.join(ROOT, 'frontend/src/features/settings/antigravity-prompt-card.ts')),
    false,
    'antigravity-prompt-card.ts must stay deleted',
  );
  assert.equal(
    fs.existsSync(path.join(ROOT, 'frontend/src/features/settings/antigravity-card.ts')),
    true,
    'antigravity-card.ts must remain intact for Settings -> Subscription Login',
  );

  const corePanel = readText('frontend/src/features/settings/core-panel.ts');
  assert.doesNotMatch(corePanel, /antigravity-prompt-card|syncAntigravityPromptTab/);
  assert.match(corePanel, /syncAntigravityAccountTab/);

  const oauthHtml = readText('frontend/src/settings-panels/oauth.html');
  assert.match(oauthHtml, /id="oauthDetailAntigravity"/);

  const oauthApi = readText('frontend/src/api/endpoint-registry/oauth.ts');
  assert.doesNotMatch(oauthApi, /\bantigravityPrompt\b/);
  assert.match(oauthApi, /\bantigravityStatus\b/);
  assert.match(oauthApi, /\bantigravityLogin\b/);
});

test('Settings stylesheet pipeline enforces button/icon centering and blocks ambient .modal margin leaks', () => {
  const manifest = JSON.parse(readText('frontend/src/styles/settings/manifest.json'));
  const sectionPaths = manifest.sections.map((s) => s.path);
  assert.ok(
    sectionPaths.includes('18-alignment-polish.css'),
    'manifest.json must register 18-alignment-polish.css',
  );
  assert.equal(
    sectionPaths.at(-1),
    '18-alignment-polish.css',
    '18-alignment-polish.css must stay last in settings/manifest.json',
  );

  const generatedEntry = readText('frontend/src/styles/settings/settings.generated.css');
  assert.match(generatedEntry, /@import "\.\/18-alignment-polish\.css";/);

  const polishCss = readText('frontend/src/styles/settings/18-alignment-polish.css');
  for (const requiredSelector of [
    '#settingsModal .settings-panel label.stg-toggle',
    '#settingsModal .settings-panel .oauth-provider-header > h3',
    '#settingsModal .settings-panel .oauth-directory-group-title-row > h3',
    '#settingsModal .settings-panel .priv-host-add > input',
    '#settingsModal .settings-panel .search-deny-row > input',
    '#settingsModal .settings-panel .ed-plan-toolbar > select',
    '#settingsModal .settings-panel .dev-int-form-row .dev-int-input',
    '#settingsModal .settings-panel .dev-int-card-head',
    '#settingsModal .settings-panel button > svg',
  ]) {
    assert.ok(
      polishCss.includes(requiredSelector),
      `18-alignment-polish.css missing alignment invariant selector: ${requiredSelector}`,
    );
  }
  assert.match(polishCss, /display:\s*inline-flex;[\s\S]*align-items:\s*center;[\s\S]*justify-content:\s*center;/);
  assert.match(polishCss, /display:\s*block;\s*\n\s*flex-shrink:\s*0;/);

  // Guard key row-alignment owners against reverting back to baseline/flex-start drift.
  const mcpCss = readText('frontend/src/styles/settings/02-mcp-apps.css');
  assert.match(mcpCss, /\.mcp-store-header-title\s*\{[^}]*align-items:\s*center;/);
  assert.match(mcpCss, /\.skills-scope-tab\s*\{[^}]*display:\s*inline-flex;[^}]*align-items:\s*center;/);
  assert.match(mcpCss, /\.skills-page-btn\s*\{[^}]*display:\s*inline-flex;[^}]*align-items:\s*center;/);

  const searchNetCss = readText('frontend/src/styles/settings/04-search-network-advanced.css');
  assert.match(searchNetCss, /\.browser-adapter-row\s*\{[^}]*align-items:\s*center;/);
  assert.match(searchNetCss, /\.proxy-bypass-footer\s*\{[^}]*align-items:\s*center;/);

  const dbCss = readText('frontend/src/styles/settings/11-database.css');
  assert.match(dbCss, /#settingsTab_database \.db-toggle-row\s*\{[^}]*align-items:\s*center;/);
  assert.match(dbCss, /#settingsTab_database \.db-engine-identity\s*\{[^}]*align-items:\s*center;/);

  const matrixCss = readText('frontend/src/styles/settings/07-access-matrix.css');
  assert.match(matrixCss, /\.stg-mx-probe\s*\{[^}]*display:\s*inline-flex;[^}]*align-items:\s*center;/);

  // Guard Settings -> Network owner auth form against inline display:flex overriding [hidden].
  const networkHtml = readText('frontend/src/settings-panels/network.html');
  const staticNetworkHtml = readText('static/settings_panels/network.html');
  assert.doesNotMatch(networkHtml, /id="settingsNetworkOwnerAuthForm"[^>]*style="[^"]*display\s*:/);
  assert.doesNotMatch(staticNetworkHtml, /id="settingsNetworkOwnerAuthForm"[^>]*style="[^"]*display\s*:/);
  assert.match(searchNetCss, /\.stg-owner-auth-form\[hidden\]\s*\{[^}]*display:\s*none;/);
  assert.ok(
    polishCss.includes('#settingsModal .settings-panel label.stg-mc-auto-toggle'),
    '18-alignment-polish.css must keep .stg-mc-auto-toggle inline-flex without modal label margin leaks',
  );
  assert.ok(
    polishCss.includes('#settingsModal .settings-panel label.stg-mc-auto-toggle > input[type="checkbox"]'),
    '18-alignment-polish.css must prevent .modal input full-width stacking on .stg-mc-auto-toggle checkboxes',
  );
});
