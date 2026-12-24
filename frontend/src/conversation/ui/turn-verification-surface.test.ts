// @vitest-environment jsdom
/** DOM integration tests for objective Proof-of-Work verification badges and 1-click verify action. */
import { describe, expect, it, vi } from 'vitest';
import { createTurnState } from '../domain/turn-store';
import { selectConversationViewModel } from '../presentation/conversation-view-model';
import { createClassicConversationRenderers } from './classic-conversation-renderers';
import { createConversationSurface, type ConversationIntent } from './conversation-surface';
import { prefillWorkUnitComposer } from './work-unit/composer';

const classicRenderers = () => createClassicConversationRenderers({
  renderSafeMarkdownHtml: (md) => md,
});

const scope = { attemptId: 'att-1', taskId: 'task-1' };

function toolSeg(
  id: string,
  toolName: string,
  input: Record<string, unknown>,
  opts: { status?: string; exitCode?: number } = {},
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
    result: { content: 'ok', status },
    _round: {
      toolName,
      toolCallId: id,
      toolArgs: input,
      status,
      llmRound: 0,
      toolContent: 'ok',
      ...scope,
      results: [{ exitCode, is_error: status === 'error' }],
    },
  };
}

describe('Proof-of-Work verification UI on ConversationSurface', () => {
  it('renders verified verdict pill on settled tool panel and file-changes bar but not the footer', () => {
    const container = document.createElement('main');
    document.body.append(container);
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
      status: 'completed',
      currentAttemptId: null,
      projectionRevision: 1,
      createdAt: 1,
      updatedAt: 2,
      settlement: {},
      projection: {
        model: 'claude-opus-4-6',
        content: 'Fixed and verified.',
        segments: [
          toolSeg('t1', 'read_file', { path: 'src/lib.rs' }),
          toolSeg('t2', 'edit_file', { path: 'src/lib.rs', target: 'a', replacement: 'b' }),
          toolSeg('t3', 'run_command', { command: 'cargo test -p tofu-core-rs' }, { exitCode: 0 }),
          { type: 'text', blockId: 'ans', llmRound: 2, ...scope, text: 'Fixed and verified.', terminal: true, deliverable: true },
        ],
        fileChanges: {
          count: 1,
          state: 'applied',
          files: [{ path: 'src/lib.rs', action: 'edit', ok: true }],
        },
      },
    } as never;
    state.laneOrder.main = ['reply'];

    const surface = createConversationSurface(container, classicRenderers());
    try {
      surface.render(selectConversationViewModel(state));
      const panel = container.querySelector<HTMLElement>('.conversation-tool-panel');
      expect(panel?.dataset.verificationStatus).toBe('verified');
      const verdict = container.querySelector<HTMLElement>('.conversation-tool-panel__verdict');
      expect(verdict?.hidden).toBe(false);
      expect(verdict?.dataset.verdict).toBe('verified');
      expect(verdict?.textContent).toContain('cargo test');

      const fcBadge = container.querySelector<HTMLElement>('.fc-verify-badge--verified');
      expect(fcBadge).not.toBeNull();
      expect(container.querySelector('.fc-verify-btn')).toBeNull();

      expect(container.querySelector('.finish-tag.model-tag')?.textContent).toContain('claude-opus-4-6');
      expect(container.querySelector('.finish-tag[class*="verify-"]')).toBeNull();
    } finally {
      surface.dispose();
      container.remove();
    }
  });

  it('flags unverified edits honestly and emits verify-turn-edits intent on click', () => {
    const container = document.createElement('main');
    document.body.append(container);
    const intents: ConversationIntent[] = [];
    const state = createTurnState('conv');
    state.turnsById['reply-unverified'] = {
      turnId: 'reply-unverified',
      presentationId: 'reply-unverified',
      runId: '',
      conversationId: 'conv',
      laneId: 'main',
      ordinal: 1,
      actor: 'assistant',
      kind: 'reply',
      status: 'completed',
      currentAttemptId: null,
      projectionRevision: 1,
      createdAt: 1,
      updatedAt: 2,
      settlement: {},
      projection: {
        model: 'claude-opus-4-6',
        content: 'Updated src/app.ts.',
        segments: [
          toolSeg('t1', 'edit_file', { path: 'src/app.ts', target: 'x', replacement: 'y' }),
          { type: 'text', blockId: 'ans', llmRound: 1, ...scope, text: 'Updated src/app.ts.', terminal: true, deliverable: true },
        ],
        fileChanges: {
          count: 1,
          state: 'applied',
          files: [{ path: 'src/app.ts', action: 'edit', ok: true }],
        },
      },
    } as never;
    state.laneOrder.main = ['reply-unverified'];

    const surface = createConversationSurface(container, {
      ...classicRenderers(),
      onIntent: (intent) => { intents.push(intent); },
    });
    try {
      surface.render(selectConversationViewModel(state));
      const verdict = container.querySelector<HTMLElement>('.conversation-tool-panel__verdict');
      expect(verdict?.hidden).toBe(false);
      expect(verdict?.dataset.verdict).toBe('unverified');

      const verifyBtn = container.querySelector<HTMLButtonElement>('.fc-verify-btn');
      expect(verifyBtn).not.toBeNull();
      verifyBtn!.click();
      expect(intents).toContainEqual(expect.objectContaining({
        type: 'verify-turn-edits',
        conversationId: 'conv',
        turnId: 'reply-unverified',
      }));

      // Verify the canonical composer prefill path targets `#userInput` (never `#msgInput`),
      // fires an `input` event, notifies send-button state, focuses `#userInput`, and is idempotent.
      const composer = document.createElement('textarea');
      composer.id = 'userInput';
      document.body.append(composer);
      const onInput = vi.fn();
      const onChanged = vi.fn();
      composer.addEventListener('input', onInput);
      const prompt = 'Run verification for src/app.ts';
      try {
        prefillWorkUnitComposer(document, prompt, onChanged);
        prefillWorkUnitComposer(document, prompt, onChanged);
        expect(composer.value).toBe(prompt);
        expect(onInput).toHaveBeenCalledTimes(2);
        expect(onChanged).toHaveBeenCalledTimes(2);
        expect(document.activeElement).toBe(composer);
      } finally {
        composer.remove();
      }
    } finally {
      surface.dispose();
      container.remove();
    }
  });

  it('hides the verdict pill while tools are actively running', () => {
    const container = document.createElement('main');
    document.body.append(container);
    const state = createTurnState('conv');
    state.turnsById['reply-live'] = {
      turnId: 'reply-live',
      presentationId: 'reply-live',
      runId: '',
      conversationId: 'conv',
      laneId: 'main',
      ordinal: 1,
      actor: 'assistant',
      kind: 'reply',
      status: 'running',
      currentAttemptId: 'att-1',
      projectionRevision: 1,
      createdAt: 1,
      updatedAt: 2,
      settlement: {},
      projection: {
        content: '',
        segments: [
          toolSeg('t1', 'edit_file', { path: 'src/app.ts', target: 'x', replacement: 'y' }, { status: 'running' }),
        ],
      },
    } as never;
    state.laneOrder.main = ['reply-live'];

    const surface = createConversationSurface(container, classicRenderers());
    try {
      surface.render(selectConversationViewModel(state));
      const verdict = container.querySelector<HTMLElement>('.conversation-tool-panel__verdict');
      expect(verdict?.hidden).toBe(true);
    } finally {
      surface.dispose();
      container.remove();
    }
  });
});
