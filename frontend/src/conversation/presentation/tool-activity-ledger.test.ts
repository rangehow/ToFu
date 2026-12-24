import { describe, expect, it } from 'vitest';
import {
  inspectionCategoryOfRound,
  inspectionCommandKind,
  selectInspectionRuns,
  summarizeToolActivity,
} from './tool-activity-ledger';
import { splitToolRowLabel } from './tool-row-typography';

const read = (extra: Record<string, unknown> = {}) => ({
  toolName: 'read_files', llmRound: 0, taskId: 'task', attemptId: 'attempt',
  attentionKind: 'routine', status: 'done', toolArgs: {}, results: [{ exitCode: 0 }], ...extra,
});
const command = (value: string, extra: Record<string, unknown> = {}) => ({
  toolName: 'run_command', llmRound: 0, taskId: 'task', attemptId: 'attempt',
  status: 'done', toolArgs: { command: value }, results: [{ exitCode: 0 }], ...extra,
});
const toolBlock = (blockId: string, round: unknown) => ({
  kind: 'tool', blockId, round,
});

describe('tool activity ledger', () => {
  it('folds only settled read-only calls from the same model round', () => {
    const blocks = [
      toolBlock('a', read()),
      toolBlock('b', command('git status --short')),
      toolBlock('c', read({ toolName: 'grep_search', llmRound: 0 })),
      toolBlock('d', read({ llmRound: 1 })),
      toolBlock('e', read({ llmRound: 1 })),
      toolBlock('f', read({ llmRound: 1, toolName: 'edit_file', attentionKind: 'important' })),
    ];
    const runs = selectInspectionRuns(blocks);
    expect(runs).toHaveLength(2);
    expect(runs[0].blockIds).toEqual(['a', 'b', 'c']);
    expect(runs[0]).toMatchObject({ readCount: 1, searchCount: 1, commandCount: 1 });
    expect(runs[1].blockIds).toEqual(['d', 'e']);
  });

  it('never folds active, failed, background, program or interactive calls', () => {
    expect(inspectionCategoryOfRound(read({ status: 'running' }))).toBeNull();
    expect(inspectionCategoryOfRound(read({ status: 'done', results: [{ exitCode: 1 }] }))).toBeNull();
    expect(inspectionCategoryOfRound(read({ _programSynthetic: true }))).toBeNull();
    expect(inspectionCategoryOfRound(read({ parentToolCallId: 'parent' }))).toBeNull();
    expect(inspectionCategoryOfRound(command('npm test', { args: { background: true } }))).toBeNull();
    expect(inspectionCategoryOfRound(read({ attentionKind: 'interactive' }))).toBeNull();
    expect(inspectionCategoryOfRound(read({ _artifactOrigin: 'saved' }))).toBeNull();
  });

  it('classifies shell inspection without admitting writes or substitutions', () => {
    for (const safe of [
      'git status --short',
      'git diff --stat',
      'git log --oneline -5',
      'git branch -a',
      'git config user.name',
      'git grep -n foo -- src',
      'rg -n "foo" src | head -20',
      "sed -n '1,80p' src/a.ts",
      'find src -name "*.ts"',
      'cat src/a.ts 2>/dev/null',
      'env FOO=1 ls src',
    ]) {
      expect(inspectionCommandKind(safe), safe).not.toBeNull();
    }
    for (const unsafe of [
      'git commit -m x',
      'git branch new-branch',
      'git config user.name someone',
      'git log --output=/tmp/out',
      'sed -i "s/a/b/" src/a.ts',
      'sed -n "1,5w out" src/a.ts',
      'rg --pre cat foo',
      'fd -x rm {}',
      'ls src > out.txt',
      'ls src 2>&1 > file',
      'git status && rm -rf src',
      'echo $(rm file)',
      'echo `date`',
      'node script.js',
      'ls src &',
      'find src -delete',
    ]) {
      expect(inspectionCommandKind(unsafe), unsafe).toBeNull();
    }
  });

  it('summarizes read/search, commands and edits without counting delegation', () => {
    expect(summarizeToolActivity([
      read(),
      command('ls src'),
      command('npm test'),
      read({ toolName: 'edit_file', attentionKind: 'important' }),
      read({ toolName: 'spawn_agents', attentionKind: 'important' }),
    ])).toEqual({ inspect: 2, run: 1, edit: 1 });
  });
});

describe('tool row label typography', () => {
  it('splits verbs from targets while preserving the exact text', () => {
    expect(splitToolRowLabel('Read src/a.ts')).toEqual({
      leading: '', verb: 'Read', separator: ' ', target: 'src/a.ts',
      targetMonospace: true,
    });
    expect(splitToolRowLabel('Apply patch: src/a.ts')).toMatchObject({
      verb: 'Apply patch', separator: ': ', target: 'src/a.ts', targetMonospace: true,
    });
    expect(splitToolRowLabel('git status --short', true)).toMatchObject({
      verb: 'git', separator: ' ', target: 'status --short', targetMonospace: true,
    });
    expect(splitToolRowLabel('Read', true)).toBeNull();
  });
});
