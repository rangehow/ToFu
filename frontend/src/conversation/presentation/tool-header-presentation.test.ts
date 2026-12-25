import { describe, expect, it } from 'vitest';
import { createToolHeaderPresentation } from './tool-header-presentation';

const header = createToolHeaderPresentation({
  translate: (key, ..._args) => key,
  writeGateRefusal: {
    resolveRefusal: (_round, meta) => (meta as { refusal?: unknown }).refusal ? { kind: 'stale', paths: [], skipped: 1, proceeded: 0 } : null,
    renderBadgeHtml: () => 'refusal reason',
  },
});
const summaries = Array.from({ length: 6 }, (_, i) => ({ status: i === 3 ? 'fail' : 'ok', detail: 'reason' }));

describe('tool effect outcome badges', () => {
  it.each(['run_command', 'write_file', 'edit_file'])('keeps %s non-entry distinct from failure', toolName => {
    const value = header.renderBadgeHtml({ toolName, status: 'error', executionEffect: {
      operationId: 'a'.repeat(32), state: 'not_started', recovery: 'reconcile', scope: 'process',
    } }, { badge: 'failed' });
    expect(value).toContain('tool.notStarted');
    expect(value).not.toContain('tool.failed');
  });

  it('keeps the producer outcome badge for a returned command instead of claiming tool failure', () => {
    const value = header.renderBadgeHtml({ toolName: 'run_command', status: 'error', executionEffect: {
      operationId: 'a'.repeat(32), state: 'returned', recovery: 'reconcile', scope: 'attempt',
    } }, { badge: 'exit 1', exitCode: 1 });
    expect(value).toContain('>exit 1<');
    expect(value).toContain('ptool-badge-info');
    expect(value).not.toContain('tool.failed');
    expect(value).not.toContain('ptool-badge-err');
  });

  it('retains the generic failure badge for a returned error without an outcome badge', () => {
    const value = header.renderBadgeHtml({ toolName: 'run_command', status: 'error', executionEffect: {
      operationId: 'a'.repeat(32), state: 'returned', recovery: 'reconcile', scope: 'attempt',
    } }, {});
    expect(value).toContain('tool.failed');
    expect(value).toContain('ptool-badge-err');
  });

  it('does not claim a definite failure when the effect outcome is unknown', () => {
    const value = header.renderBadgeHtml({ toolName: 'run_command', status: 'error', executionEffect: {
      operationId: 'a'.repeat(32), state: 'unknown', recovery: 'reconcile', scope: 'process',
    } }, {});
    expect(value).toContain('tool.effectUnknown');
    expect(value).toContain('ptool-badge-warn');
    expect(value).toContain('data-tool-effect-outcome="unknown"');
    expect(value).not.toContain('tool.failed');
  });
});

describe('skill resource headers', () => {
  it.each(['done', 'completed'])('shows only the result size after a %s skill load', status => {
    const markup = header.renderBadgeHtml({
      toolName: 'load_skill', status, toolTokens: 8800,
    }, { badge: '📦 loaded' });
    expect(markup).toContain('>8.8k tok<');
    expect(markup).not.toContain('loaded');
    expect(markup).not.toContain('📦');
  });

  it('keeps skill-load failures and other tool badges visible', () => {
    expect(header.renderBadgeHtml({
      toolName: 'load_skill', status: 'error', toolTokens: 8800,
    }, { badge: '❌ blocked' })).toContain('tool.failed');
    expect(header.renderBadgeHtml({
      toolName: 'search_skills', status: 'done', toolTokens: 8800,
    }, { badge: '🔎 3 matches' })).toContain('🔎 3 matches');
  });
  it('recovers the searched name for a describe-only search_tools row', () => {
    expect(header.queryText({
      toolName: 'search_tools', query: 'Search tools',
      toolArgs: JSON.stringify({ describe: 'project_memory', detail: 'compact' }),
    })).toBe('Search tools: project_memory');
    expect(header.queryText({
      toolName: 'search_tools', query: 'Search tools',
      toolArgs: JSON.stringify({ names: ['update_task_progress', 'rule_board'] }),
    })).toBe('Search tools: update_task_progress, rule_board');
    expect(header.queryText({
      toolName: 'search_tools', query: 'Search tools: "git"',
      toolArgs: JSON.stringify({ query: 'git' }),
    })).toBe('Search tools: "git"');
  });

  it('recovers file paths and line ranges for historical bare read_file calls', () => {
    expect(header.queryText({
      toolName: 'read_file',
      query: 'Read file',
      toolArgs: JSON.stringify({ reads: [{ path: 'frontend/src/main.ts', start_line: 10, end_line: 45 }] }),
    })).toBe('Read frontend/src/main.ts L10-45');
    expect(header.queryText({
      toolName: 'read_file',
      query: 'Read file',
      toolArgs: { reads: [{ path: 'a/index.ts', start_line: 1, limit: 20 }, { path: 'b/index.ts' }] },
    })).toBe('Read 2 files: a/index.ts L1-20; b/index.ts');
    expect(header.queryText({
      toolName: 'read_file',
      query: '',
      toolArgs: { paths: ['src/one.rs', 'src/two.rs'] },
    })).toBe('Read 2 files: one.rs; two.rs');
    expect(header.queryText({
      toolName: 'read_file',
      query: 'Read file',
      toolArgs: {},
    })).toBe('Read file');
  });

  it('recovers the skill and relative resource path from a historical row', () => {
    const args = {
      skill_id: 'skillhub', resource: 'skill://skillhub/references/search-and-discover.md',
    };
    expect(header.queryText({
      toolName: 'read_skill_resource', query: 'Read skill resource: skill://skillhub/references/search-and-discover.md',
      toolArgs: JSON.stringify(args),
    })).toBe('Read skillhub: references/search-and-discover.md');
    expect(header.queryText({
      toolName: 'read_skill_resource', query: 'Read skill resource: references/search-and-discover.md',
      toolArgs: args,
    })).toBe('Read skillhub: references/search-and-discover.md');
    expect(header.queryText({ toolName: 'read_skill_resource', toolArgs: args })).toBe('');
  });

  it('replaces the legacy ready badge with the ordinary read-result size', () => {
    const markup = header.renderBadgeHtml({
      toolName: 'read_skill_resource', status: 'done', toolTokens: 1530,
    }, { badge: '📦 ready', fetchedChars: 6123 });
    expect(markup).toContain('>1.5k tok<');
    expect(markup).toContain('(6,123 chars)');
    expect(markup).not.toContain('ready');
    expect(markup).not.toContain('ptool-badge-ok');
  });

  it('uses character size when token telemetry is unavailable', () => {
    const markup = header.renderBadgeHtml({
      toolName: 'read_skill_resource', status: 'done',
    }, { badge: '', fetchedChars: 6123 });
    expect(markup).toContain('>6k chars<');
    expect(markup).not.toContain('ready');
  });

  it('keeps resource-read failures visible', () => {
    const markup = header.renderBadgeHtml({
      toolName: 'read_skill_resource', status: 'error', toolTokens: 10,
    }, { badge: '❌ blocked' });
    expect(markup).toContain('tool.failed');
    expect(markup).toContain('ptool-badge-err');
    expect(markup).not.toContain('ready');
  });
});

describe('batch header operation counts', () => {
  it.each(['edit_file', 'apply_diffs', 'insert_contents'])('counts outcomes for %s, not distinct files or tokens', toolName => {
    const round = Object.freeze({ toolName, status: 'done', toolTokens: 1000 });
    const meta = Object.freeze({ editSummaries: summaries, badge: '6/6 edits', writeOk: false });
    const before = JSON.stringify([round, meta]);
    const markup = header.renderBadgeHtml(round, meta);
    expect(markup).toContain('>5/6<');
    expect(markup).toContain('ptool-badge-err');
    expect(markup).not.toMatch(/reason|tok|edits/);
    expect(JSON.stringify([round, meta])).toBe(before);
  });

  it('makes complete success green', () => {
    const markup = header.renderBadgeHtml({ toolName: 'edit_file', status: 'done' }, {
      editSummaries: summaries.map(() => ({ status: 'ok' })), writeOk: true,
    });
    expect(markup).toContain('>6/6<');
    expect(markup).toContain('ptool-badge-ok');
  });

  it.each([{ writeOk: false }, { type: 'error' }, { refusal: { kind: 'stale' } }])('keeps conflicting failure verdicts red: %j', failure => {
    const markup = header.renderBadgeHtml({ toolName: 'edit_file', status: 'done' }, {
      ...failure, editSummaries: [{ status: 'ok' }],
    });
    expect(markup).toContain('>1/1<');
    expect(markup).toContain('ptool-badge-err');
    expect(markup).not.toContain('refusal reason');
  });

  it('does not treat unknown per-edit status as success', () => {
    expect(header.renderBadgeHtml({ toolName: 'edit_file' }, {
      editSummaries: [{ status: 'ok' }, {}, null],
    })).toMatch(/ptool-badge-err[^>]*>1\/3</);
  });

  it('recovers legacy counts without promoting invalid ratios', () => {
    expect(header.renderBadgeHtml({ toolName: 'edit_file' }, { badge: '2/3 edits' })).toContain('>2/3<');
    expect(header.renderBadgeHtml({ toolName: 'edit_file' }, { badge: '4/3 edits' })).toBe('');
  });

  it('reports zero applied on a known rejected request, not fake success from arguments', () => {
    const round = { toolName: 'edit_file', toolArgs: { edits: [{ path: 'a' }, { path: 'b' }] } };
    expect(header.renderBadgeHtml(round, {})).toBe('');
    expect(header.renderBadgeHtml({ ...round, status: 'rejected' }, {})).toContain('>0/2<');
    expect(header.renderBadgeHtml({ toolName: 'edit_file', status: 'error' }, {})).toContain('tool.failed');
  });
});

describe('missing tool call details', () => {
  it.each([
    { toolName: 'external_tool', query: '$', status: 'searching' },
    { toolName: 'external_tool', query: ' $ ', status: 'done', toolContent: 'recorded output' },
    { toolName: 'external_tool', query: '', status: 'done', toolContent: 'recorded output' },
  ])('replaces a prompt-only or absent ACP title with explicit missing details: %j', round => {
    expect(header.queryText(round)).toBe('tool.detailsUnavailable');
  });

  it.each([
    { toolName: 'run_command', query: '{"command":"ls -la"}', status: 'done' },
    { toolName: 'code_exec', query: '{"code":"return 1;"}', status: 'searching' },
    { toolName: 'run_command', query: '$', status: 'done' },
    { toolName: 'code_exec', query: '', status: 'searching' },
  ])('replaces missing or serialized command evidence with an explicit hint: %j', round => {
    expect(header.queryText(round)).toBe('toolCommandExecution.commandUnavailable');
  });

  it('keeps real recorded native queries and non-shell ACP titles', () => {
    expect(header.queryText({ toolName: 'run_command', query: '$ cargo test' })).toBe('$ cargo test');
    expect(header.queryText({ toolName: 'external_tool', query: 'Read repository' })).toBe('Read repository');
  });
});
