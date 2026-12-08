'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');

const root = path.resolve(__dirname, '..');
const html = fs.readFileSync(path.join(root, 'index.html'), 'utf8');

test('network latency stays visible in the topbar instead of hiding in a status menu', () => {
  const tools = html.indexOf('class="topbar-tools"');
  const badge = html.indexOf('id="netLatencyBadge"');
  const shellEnd = html.indexOf('<!-- APPLICATION_SHELL_FRAGMENT:paper_workspace -->');
  assert.ok(tools >= 0, 'topbar tools container is present');
  assert.ok(badge > tools, 'latency badge is inside the topbar tools region');
  assert.ok(badge < shellEnd, 'latency badge is inside the topbar');
  assert.ok(!html.includes('topbar-status-menu'), 'no status menu wraps the badge');
  assert.ok(!html.includes('optimizerBadge'), 'no optimizer badge remains');
  assert.ok(!html.includes('optimizerPanel'), 'no optimizer panel remains');
});

test('debug mode lives in the sidebar header', () => {
  const debug = html.indexOf('id="debugToggle"');
  const sidebarEnd = html.indexOf('<div class="sidebar-action-row">');
  assert.ok(debug >= 0, 'debug toggle is present');
  assert.ok(debug < sidebarEnd, 'debug toggle is in the sidebar header');
});
