/** Objective Proof-of-Work & Verification Receipt classification tests. */
import { describe, expect, it } from 'vitest';
import { createTurnState } from '../domain/turn-store';
import { selectConversationViewModel } from './conversation-view-model';
import {
  hasPostEditDiagnosticError,
  summarizeTurnVerification,
} from './turn-verification-receipt';
import type { ConversationTurnViewModel } from './view-model/types';

const scope = { attemptId: 'att-1', taskId: 'task-1' };

function makeTurn(
  segments: ReadonlyArray<Record<string, unknown>>,
  extra: Record<string, unknown> = {},
  status = 'completed',
): ConversationTurnViewModel {
  const state = createTurnState('conv');
  state.turnsById.reply = {
    turnId: 'reply',
    presentationId: 'reply',
    runId: '',
    conversationId: 'conv',
    laneId: 'main',
    ordinal: 1,
    actor: 'assistant',
    kind: 'reply',
    status,
    currentAttemptId: null,
    projectionRevision: 1,
    createdAt: 1,
    updatedAt: 2,
    settlement: {},
    projection: {
      content: 'Done.',
      segments,
      ...extra,
    },
  } as never;
  state.laneOrder.main = ['reply'];
  return selectConversationViewModel(state).mainLane.turns[0];
}

function toolSeg(
  id: string,
  toolName: string,
  input: Record<string, unknown>,
  opts: { status?: string; exitCode?: number; content?: string } = {},
) {
  const status = opts.status ?? 'done';
  const exitCode = opts.exitCode ?? (status === 'error' ? 1 : 0);
  return {
    type: 'tool_use',
    blockId: id,
    id,
    name: toolName,
    llmRound: 0,
    ...scope,
    input,
    result: { content: opts.content ?? 'ok', status },
    _round: {
      toolName,
      toolCallId: id,
      toolArgs: input,
      status,
      llmRound: 0,
      toolContent: opts.content ?? 'ok',
      ...scope,
      results: [{ exitCode, is_error: status === 'error' }],
    },
  };
}

describe('summarizeTurnVerification', () => {
  it('returns null for pure prose turns with zero tool calls and no file changes', () => {
    const turn = makeTurn([
      { type: 'text', blockId: 'ans', llmRound: 0, ...scope, text: 'Hello!', terminal: true, deliverable: true },
    ]);
    expect(summarizeTurnVerification(turn)).toBeNull();
  });

  it('marks edits followed by passing verification command as verified', () => {
    const turn = makeTurn([
      toolSeg('t1', 'read_file', { path: 'src/lib.rs' }),
      toolSeg('t2', 'edit_file', { path: 'src/lib.rs', target: 'a', replacement: 'b' }),
      toolSeg('t3', 'run_command', { command: 'cargo test --locked --offline -p tofu-core-rs' }, { exitCode: 0 }),
      { type: 'text', blockId: 'ans', llmRound: 2, ...scope, text: 'Fixed.', terminal: true, deliverable: true },
    ]);
    const receipt = summarizeTurnVerification(turn)!;
    expect(receipt.status).toBe('verified');
    expect(receipt.needsVerification).toBe(false);
    expect(receipt.readCount).toBe(1);
    expect(receipt.editCount).toBe(1);
    expect(receipt.commandCount).toBe(1);
    expect(receipt.editedPaths).toEqual(['src/lib.rs']);
    expect(receipt.verificationCommands).toHaveLength(1);
    expect(receipt.verificationCommands[0].passed).toBe(true);
    expect(receipt.verificationCommands[0].label).toContain('cargo test');
  });

  it('marks edits without any post-edit check honestly as unverified', () => {
    const turn = makeTurn([
      toolSeg('t1', 'run_command', { command: 'cargo test' }, { exitCode: 0 }),
      toolSeg('t2', 'edit_file', { path: 'src/app.ts', target: 'x', replacement: 'y' }),
      // Only a pure read command after the edit does NOT verify the change!
      toolSeg('t3', 'run_command', { command: 'git status -sb' }, { exitCode: 0 }),
      { type: 'text', blockId: 'ans', llmRound: 2, ...scope, text: 'Updated.', terminal: true, deliverable: true },
    ]);
    const receipt = summarizeTurnVerification(turn)!;
    expect(receipt.status).toBe('unverified');
    expect(receipt.needsVerification).toBe(true);
    expect(receipt.editCount).toBe(1);
  });

  it('marks failing post-edit verification command as failed', () => {
    const turn = makeTurn([
      toolSeg('t1', 'edit_file', { path: 'src/app.ts', target: 'x', replacement: 'y' }),
      toolSeg('t2', 'run_command', { command: 'npm run test' }, { status: 'error', exitCode: 1 }),
      { type: 'text', blockId: 'ans', llmRound: 1, ...scope, text: 'Test failed.', terminal: true, deliverable: true },
    ]);
    const receipt = summarizeTurnVerification(turn)!;
    expect(receipt.status).toBe('failed');
    expect(receipt.needsVerification).toBe(false);
    expect(receipt.verificationCommands[0].passed).toBe(false);
    expect(receipt.verificationCommands[0].exitCode).toBe(1);
  });

  it.each([
    'npm install', 'git add .', 'python script.py', 'echo "cargo test"',
    'rg pytest', 'cat vitest.config.ts', 'npm run test-data', 'cargo fmt',
    'jest --version', 'cargo test || true', 'npm test | tail', 'pytest; echo ok',
  ])('does not treat %s as verification, regardless of outcome', command => {
    const commands = [
      toolSeg('t1', 'run_command', { command }),
      toolSeg('t2', 'run_command', { command }, { status: 'error' }),
    ];
    expect(summarizeTurnVerification(makeTurn(commands))).toMatchObject({
      status: 'inspected', commandCount: 2, errorCount: 1, verificationCommands: [],
    });
    expect(summarizeTurnVerification(makeTurn([
      toolSeg('edit', 'edit_file', { path: 'app.ts' }), ...commands,
    ]))).toMatchObject({ status: 'unverified', needsVerification: true, verificationCommands: [] });
  });

  it('accepts explicit checks with directory and environment prefixes and numeric string exits', () => {
    const check = toolSeg('t1', 'run_command', { command: 'cd frontend && CI=1 npx vitest run' });
    const turn = makeTurn([{ ...check, _round: { ...check._round, results: [{ exit_code: '0' }] } }]);
    expect(summarizeTurnVerification(turn)).toMatchObject({
      status: 'verified', verificationCommands: [{ passed: true, exitCode: 0 }],
    });
  });

  it.each([{}, { exitCode: '' }, { exitCode: false }, { exitCode: 'unknown' },
    { exitCode: 'background' }, { backgrounded: true, exitCode: 0 },
  ])('does not invent success from incomplete results %j', result => {
    const check = toolSeg('t1', 'run_command', { command: 'cargo test' });
    const turn = makeTurn([{ ...check, _round: { ...check._round, results: [result] } }]);
    expect(summarizeTurnVerification(turn)).toMatchObject({ status: 'inspected', verificationCommands: [] });
  });

  it('keeps failures without exit codes until a matching settled retry', () => {
    const input = { command: 'npm test', cwd: 'frontend' };
    const failed = toolSeg('t1', 'run_command', input, { status: 'error' });
    failed._round.results = [];
    const attempts = [
      failed,
      toolSeg('t2', 'edit_file', { path: 'frontend/app.ts' }),
      toolSeg('t3', 'run_command', { ...input, cwd: 'other' }),
      toolSeg('t4', 'run_command', { command: 'npm run lint' }),
      toolSeg('t5', 'run_command', input, { status: 'running' }),
    ];
    const receipt = summarizeTurnVerification(makeTurn(attempts))!;
    expect(receipt.status).toBe('failed');
    expect(receipt.verificationCommands[0]).toMatchObject({ passed: false, exitCode: null });
    const retry = toolSeg('t6', 'run_command', input);
    const resolved = summarizeTurnVerification(makeTurn([...attempts, retry]))!;
    expect(resolved.status).toBe('verified');
    expect(resolved.verificationCommands.map(c => c.passed)).toEqual([false, true, true, true]);
  });

  it('preserves nonzero exits and uses the latest settled attempt after an edit', () => {
    const input = { command: 'pytest' };
    const failed = toolSeg('fail', 'run_command', input, { exitCode: 2 });
    failed._round.results.push({ exitCode: 0, is_error: false });
    const edit = toolSeg('edit', 'edit_file', { path: 'app.py' });
    const passed = toolSeg('pass', 'run_command', input);
    const receipt = summarizeTurnVerification(makeTurn([edit, passed, failed]))!;
    expect(receipt.status).toBe('failed');
    expect(receipt.verificationCommands[1].exitCode).toBe(2);
    expect(summarizeTurnVerification(makeTurn([edit, failed, passed]))?.status).toBe('verified');
    expect(summarizeTurnVerification(makeTurn([failed, passed]))?.status).toBe('verified');
  });

  it('marks read-only exploration turns as inspected', () => {
    const turn = makeTurn([
      toolSeg('t1', 'grep_search', { pattern: 'compose_system_prompt' }),
      toolSeg('t2', 'read_file', { path: 'packages/tofu-core-rs/src/engine/tools/surface.rs' }),
      { type: 'text', blockId: 'ans', llmRound: 1, ...scope, text: 'Found it.', terminal: true, deliverable: true },
    ]);
    const receipt = summarizeTurnVerification(turn)!;
    expect(receipt.status).toBe('inspected');
    expect(receipt.readCount).toBe(2);
    expect(receipt.editCount).toBe(0);
    expect(receipt.needsVerification).toBe(false);
  });

  it('surfaces model rerouting / fallback honesty cleanly', () => {
    const turn = makeTurn(
      [
        toolSeg('t1', 'read_file', { path: 'README.md' }),
        { type: 'text', blockId: 'ans', llmRound: 1, ...scope, text: 'Read it.', terminal: true, deliverable: true },
      ],
      {
        orchestration: {
          modelRoute: { selectedModel: 'claude-opus-4-6', resolvedModel: 'claude-sonnet-4-6', role: 'chat', tier: 'fast' },
        },
      },
    );
    const receipt = summarizeTurnVerification(turn)!;
    expect(receipt.rerouted).toBe(true);
    expect(receipt.rerouteSummary).toBe('claude-opus-4-6 → claude-sonnet-4-6');
  });

  it('flags unresolved post-edit Diagnostics [error] on the final edit as failed', () => {
    const turn = makeTurn([
      toolSeg('t1', 'edit_file', { path: 'src/main.rs', target: 'a', replacement: 'b' }, {
        content: 'Edited src/main.rs\n[Diagnostics for src/main.rs]\n  12:4: [error] mismatched types',
      }),
      toolSeg('t2', 'run_command', { command: 'npm run lint' }),
    ]);
    const receipt = summarizeTurnVerification(turn)!;
    expect(receipt.syntaxErrorsDetected).toBe(true);
    expect(receipt.status).toBe('failed');
  });

  it('clears earlier edit diagnostics once a follow-up edit and passing check succeed', () => {
    const turn = makeTurn([
      toolSeg('t1', 'edit_file', { path: 'src/main.rs', target: 'a', replacement: 'bad' }, {
        content: 'Edited src/main.rs\n[Diagnostics for src/main.rs]\n  12:4: [error] expected ;',
      }),
      toolSeg('t2', 'edit_file', { path: 'src/main.rs', target: 'bad', replacement: 'good;' }, {
        content: 'Edited src/main.rs',
      }),
      toolSeg('t3', 'run_command', { command: 'cargo check -p tofu-core-rs' }, { exitCode: 0 }),
      { type: 'text', blockId: 'ans', llmRound: 2, ...scope, text: 'Fixed.', terminal: true, deliverable: true },
    ]);
    const receipt = summarizeTurnVerification(turn)!;
    expect(receipt.syntaxErrorsDetected).toBe(true);
    expect(receipt.status).toBe('verified');
  });

  it('detects warm LSP single-file and cross-file [error] blocks while ignoring [warning]-only blocks', () => {
    expect(hasPostEditDiagnosticError(
      'Edited src/lib.rs\n[LSP Diagnostics for src/lib.rs]\n  10:2: [error] mismatched types',
    )).toBe(true);
    expect(hasPostEditDiagnosticError(
      'Edited src/lib.rs\n[LSP Cross-File Diagnostics (newly introduced after editing src/lib.rs)]\n  src/main.rs:8:5: [error] missing argument',
    )).toBe(true);
    expect(hasPostEditDiagnosticError(
      'Edited src/lib.rs\n[LSP Diagnostics for src/lib.rs]\n  10:2: [warning] unused variable `x`',
    )).toBe(false);

    const warnOnlyTurn = makeTurn([
      toolSeg('t1', 'edit_file', { path: 'src/lib.rs', target: 'a', replacement: 'b' }, {
        content: 'Edited src/lib.rs\n[LSP Diagnostics for src/lib.rs]\n  10:2: [warning] unused variable',
      }),
      { type: 'text', blockId: 'ans', llmRound: 1, ...scope, text: 'Done.', terminal: true, deliverable: true },
    ]);
    const warnReceipt = summarizeTurnVerification(warnOnlyTurn)!;
    expect(warnReceipt.syntaxErrorsDetected).toBe(false);
    expect(warnReceipt.status).toBe('unverified');

    const crossFileErrTurn = makeTurn([
      toolSeg('t1', 'edit_file', { path: 'src/lib.rs', target: 'a', replacement: 'b' }, {
        content: 'Edited src/lib.rs\n[LSP Cross-File Diagnostics (newly introduced after editing src/lib.rs)]\n  src/main.rs:8:5: [error] expected 2 arguments',
      }),
      { type: 'text', blockId: 'ans', llmRound: 1, ...scope, text: 'Done.', terminal: true, deliverable: true },
    ]);
    const errReceipt = summarizeTurnVerification(crossFileErrTurn)!;
    expect(errReceipt.syntaxErrorsDetected).toBe(true);
    expect(errReceipt.status).toBe('failed');
  });
});
