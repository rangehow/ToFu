import { describe, expect, it } from 'vitest';
import {
  parseToolRowIntent,
  selectExplorationRuns,
  summarizePanelActivity,
} from './tool-row-presentation';
import { toolCategoryOf, toolFilterBucketOf } from './tool-summary-identity';

describe('parseToolRowIntent', () => {
  it('never splits bare fallback phrases like Read file into fake monospace targets', () => {
    for (const bare of [
      'Read file', 'Read files', 'Read files (empty)', 'Delete file', 'Move file',
      'Apply patch', 'Run command', 'Web search', 'Fetch URL', 'Search tools', 'Git status',
    ]) {
      expect(parseToolRowIntent(bare, { toolName: 'read_file' })).toBeNull();
    }
  });

  it('splits single-file Read into verb, muted dir, crisp filename, and line range', () => {
    expect(parseToolRowIntent('Read frontend/src/conversation/ui/tool-summary.ts L10-65')).toEqual({
      verb: 'Read',
      separator: ' ',
      pathDir: 'frontend/src/conversation/ui/',
      pathFile: 'tool-summary.ts',
      range: 'L10-65',
      scope: undefined,
    });
    expect(parseToolRowIntent('Read Cargo.toml')).toEqual({
      verb: 'Read',
      separator: ' ',
      pathDir: '',
      pathFile: 'Cargo.toml',
      range: undefined,
      scope: undefined,
    });
  });

  it('parses multi-file reads, edits with descriptions, moves, and pattern searches', () => {
    expect(parseToolRowIntent('Read 3 files: a.ts L1-20; b.ts; dir/c.ts')).toEqual({
      verb: 'Read 3 files',
      separator: ': ',
      target: 'a.ts L1-20; b.ts; dir/c.ts',
      targetKind: 'code',
    });
    expect(parseToolRowIntent('Edit src/app.ts — fix header alignment')).toEqual({
      verb: 'Edit',
      separator: ' ',
      pathDir: 'src/',
      pathFile: 'app.ts',
      range: undefined,
      scope: ' — fix header alignment',
    });
    expect(parseToolRowIntent('Search /ptool-row/ in frontend/src/styles')).toEqual({
      verb: 'Search',
      separator: ' ',
      target: '/ptool-row/',
      targetKind: 'code',
      scope: ' in frontend/src/styles',
    });
    expect(parseToolRowIntent('Move src/old.ts → src/new.ts')).toEqual({
      verb: 'Move',
      separator: ' ',
      target: 'src/old.ts → src/new.ts',
      targetKind: 'code',
    });
  });

  it('strips duplicate leading $ prompts from commands and highlights the executable', () => {
    expect(parseToolRowIntent('$ git log -n 5 --oneline', { command: true, toolName: 'run_command' })).toEqual({
      verb: 'git',
      separator: ' ',
      target: 'log -n 5 --oneline',
      targetKind: 'code',
      isCommand: true,
    });
    expect(parseToolRowIntent('$ echo "=== CHECK ==="', { toolName: 'run_command' })).toEqual({
      verb: 'echo',
      separator: ' ',
      target: '"=== CHECK ==="',
      targetKind: 'code',
      isCommand: true,
    });
  });

  it('flattens multi-line batch URL and search labels onto one readable line', () => {
    expect(parseToolRowIntent('2 URLs:\n• https://developers.openai.com/api/docs\n• https://docs.rs/tokio')).toEqual({
      verb: '2 URLs',
      separator: ' · ',
      target: 'developers.openai.com/api/docs, docs.rs/tokio',
      targetKind: 'code',
    });
    expect(parseToolRowIntent('2 searches:\n• rust tokio\n• vitest jsdom')).toEqual({
      verb: '2 searches',
      separator: ' · ',
      target: 'rust tokio · vitest jsdom',
      targetKind: 'text',
    });
  });
});

describe('tool categories and panel activity breakdown', () => {
  it('classifies modern filesystem, search, edit, run, web, and agent tools accurately', () => {
    expect(toolCategoryOf('read_file')).toBe('read');
    expect(toolCategoryOf('list_files')).toBe('read');
    expect(toolCategoryOf('git_diff')).toBe('read');
    expect(toolCategoryOf('grep_search')).toBe('search');
    expect(toolCategoryOf('glob')).toBe('search');
    expect(toolCategoryOf('edit_file')).toBe('edit');
    expect(toolCategoryOf('apply_patch')).toBe('edit');
    expect(toolCategoryOf('run_command')).toBe('run');
    expect(toolCategoryOf('web_fetch')).toBe('web');
    expect(toolCategoryOf('spawn_agents')).toBe('agent');

    expect(toolFilterBucketOf('read_file')).toBe('read');
    expect(toolFilterBucketOf('grep_search')).toBe('read');
    expect(toolFilterBucketOf('run_command')).toBe('run');
    expect(toolFilterBucketOf('edit_file')).toBe('edit');
    expect(toolFilterBucketOf('web_fetch')).toBe('other');

    expect(summarizePanelActivity([
      { name: 'read_file' },
      { name: 'grep_search' },
      { name: 'run_command' },
      { name: 'edit_file' },
      { name: 'web_fetch' },
    ])).toEqual({ read: 2, run: 1, edit: 1, other: 1 });
  });
});

describe('selectExplorationRuns', () => {
  const mkTool = (id: string, toolName: string, llmRound: number, extra: Record<string, unknown> = {}) => ({
    kind: 'tool',
    blockId: id,
    round: {
      taskId: 't1', attemptId: 'a1', llmRound, toolName, status: 'done',
      attentionKind: 'routine', results: [{ exitCode: 0 }],
      ...extra,
    },
    source: { taskId: 't1', attemptId: 'a1', llmRound, name: toolName },
  });

  it('keeps 1-2 read-only calls directly visible and folds >=3 consecutive settled calls in one round', () => {
    const pair = [
      mkTool('r1', 'read_file', 0, { toolArgs: { path: 'src/a.ts' } }),
      mkTool('r2', 'grep_search', 0, { toolArgs: { query: 'foo' } }),
    ];
    expect(selectExplorationRuns(pair)).toEqual([]);

    const burst = [
      mkTool('b1', 'read_file', 1, { toolArgs: { path: 'src/alpha.ts' } }),
      mkTool('b2', 'read_file', 1, { toolArgs: { path: 'src/beta.ts' } }),
      mkTool('b3', 'grep_search', 1, { toolArgs: { query: 'marker' } }),
      mkTool('b4', 'run_command', 1, { toolArgs: { command: 'git worktree list' }, attentionKind: 'important' }),
    ];
    const runs = selectExplorationRuns(burst);
    expect(runs).toHaveLength(1);
    expect(runs[0]).toEqual({
      id: 'inspection:b1',
      blockIds: ['b1', 'b2', 'b3', 'b4'],
      readCount: 2,
      searchCount: 1,
      commandCount: 1,
      previewTargets: ['alpha.ts', 'beta.ts', 'marker'],
    });
  });

  it('never folds failed, active, edit, or mutating shell calls', () => {
    const mixed = [
      mkTool('m1', 'read_file', 2, { toolArgs: { path: 'a.ts' } }),
      mkTool('m2', 'read_file', 2, { status: 'error', toolArgs: { path: 'b.ts' } }),
      mkTool('m3', 'read_file', 2, { toolArgs: { path: 'c.ts' } }),
      mkTool('m4', 'run_command', 2, { toolArgs: { command: 'rm -rf tmp && echo done' }, attentionKind: 'important' }),
      mkTool('m5', 'edit_file', 2, { toolArgs: { path: 'c.ts' }, attentionKind: 'important' }),
    ];
    expect(selectExplorationRuns(mixed)).toEqual([]);
  });
});
