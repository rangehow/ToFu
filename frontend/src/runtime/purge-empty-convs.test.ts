// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import mainSource from './sections/main.js?raw';
import catalogSource from './sections/core/conversation_catalog.js?raw';

interface ConversationShell {
  id: string;
  title?: string;
  _localOnly?: boolean;
  _serverRev?: number;
  _serverTurnCount?: number;
  _turnSnapshotRequired?: boolean;
  _serverBusy?: boolean;
  _coordinatorSource?: string | null;
  projectPath?: string;
  createdAt?: number;
  updatedAt?: number;
  turns?: unknown[];
}

function extractFunction(source: string, name: string): string {
  const signature = `function ${name}(`;
  const start = source.indexOf(signature);
  if (start < 0) throw new Error(`Missing ${signature}`);
  const open = source.indexOf('{', start);
  let depth = 0;
  for (let i = open; i < source.length; i += 1) {
    if (source[i] === '{') depth += 1;
    else if (source[i] === '}') {
      depth -= 1;
      if (depth === 0) return source.slice(start, i + 1);
    }
  }
  throw new Error(`Unterminated ${signature}`);
}

function createHarness(initial: ConversationShell[], activeConvId: string | null = null) {
  const script = [
    extractFunction(catalogSource, '_catalogRevision'),
    extractFunction(catalogSource, '_catalogTurnCount'),
    extractFunction(catalogSource, '_newCatalogShell'),
    extractFunction(catalogSource, '_mergeCatalogRow'),
    extractFunction(mainSource, '_purgeEmptyConvs'),
    'return { _newCatalogShell, _mergeCatalogRow, _purgeEmptyConvs, getConversations: () => conversations, setConversations: (next) => { conversations = next; }, setActiveConvId: (id) => { activeConvId = id; } };',
  ].join('\n');

  const runtimeScope = {
    ConversationTurnRead: {
      ordered: (conv: ConversationShell) => conv.turns ?? [],
    },
  };
  const applySettings = (conv: ConversationShell, settings: Record<string, unknown>) => {
    if (typeof settings._coordinatorSource === 'string') {
      conv._coordinatorSource = settings._coordinatorSource;
    }
    if (typeof settings.projectPath === 'string') {
      conv.projectPath = settings.projectPath;
    }
  };
  const factory = new Function(
    'conversations',
    'activeConvId',
    'runtimeScope',
    '_applySettingsToConv',
    script,
  );
  return factory(initial, activeConvId, runtimeScope, applySettings) as {
    _newCatalogShell(row: Record<string, unknown>): ConversationShell;
    _mergeCatalogRow(local: ConversationShell, row: Record<string, unknown>): boolean;
    _purgeEmptyConvs(): void;
    getConversations(): ConversationShell[];
    setConversations(next: ConversationShell[]): void;
    setActiveConvId(id: string | null): void;
  };
}

describe('_purgeEmptyConvs', () => {
  it('purges purely local empty drafts while preserving server-backed rev-less worker shells and project drafts', () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const harness = createHarness([], 'active-draft');

    // Exact shape produced by presence.js adoptPage() from CoordinatorConversationPage (no `rev`).
    const workerShell = harness._newCatalogShell({
      id: 'worker-15082de381a8dafbf673dde3',
      title: 'Empty worker task',
      msgCount: 0,
      createdAt: 1000,
      updatedAt: 2000,
      busy: false,
      settings: { _coordinatorSource: 'coord-1', folderId: null },
    });
    expect(workerShell._serverRev).toBeUndefined();
    expect(workerShell._localOnly).toBe(false);

    // Exact shape produced by main_toolbar_ui.js adopt() after Api.conversations.createEmptyChat() (no `rev`).
    const emptyServerChat = harness._newCatalogShell({
      id: 'conv-empty-server',
      title: 'New Chat',
    });

    // Server-backed catalog row with explicit integer rev 0.
    const catalogRevZero = harness._newCatalogShell({
      id: 'conv-rev-zero',
      title: 'Untitled',
      msgCount: 0,
      rev: 0,
    });

    harness.setConversations([
      { id: 'draft-local', title: 'New Chat', _localOnly: true },
      { id: 'draft-bare', title: 'New Chat' },
      { id: 'draft-with-project', title: 'New Chat', _localOnly: true, projectPath: '/workspace/repo' },
      { id: 'active-draft', title: 'New Chat', _localOnly: true },
      { id: 'draft-with-turn', title: 'New Chat', _localOnly: true, turns: [{ id: 't1' }] },
      workerShell,
      emptyServerChat,
      catalogRevZero,
    ]);

    harness._purgeEmptyConvs();

    expect(harness.getConversations().map((c) => c.id)).toEqual([
      'draft-with-project',
      'active-draft',
      'draft-with-turn',
      'worker-15082de381a8dafbf673dde3',
      'conv-empty-server',
      'conv-rev-zero',
    ]);
    expect(warn).toHaveBeenCalledTimes(1);
    expect(String(warn.mock.calls[0][0])).toContain('Purged 2 empty convs');

    // Re-running with only retained rows does not purge or log again.
    harness._purgeEmptyConvs();
    expect(warn).toHaveBeenCalledTimes(1);
    warn.mockRestore();
  });

  it('retains a local draft once merged with a rev-less server catalog row', () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const draft: ConversationShell = { id: 'worker-promoted', title: 'New Chat', _localOnly: true };
    const harness = createHarness([draft], null);
    harness._mergeCatalogRow(draft, {
      id: 'worker-promoted',
      title: 'Worker',
      msgCount: 0,
      settings: { _coordinatorSource: 'coord-1' },
    });
    harness._purgeEmptyConvs();
    expect(harness.getConversations().map((c) => c.id)).toEqual(['worker-promoted']);
    expect(warn).not.toHaveBeenCalled();
    warn.mockRestore();
  });
});

describe('server busy projection', () => {
  it('carries the authoritative boolean busy flag and clears it on a newer idle response', () => {
    const harness = createHarness([], null);
    const shell = harness._newCatalogShell({
      id: 'worker-busy', title: 'Worker', msgCount: 1, createdAt: 1, updatedAt: 2,
      busy: true, settings: { _coordinatorSource: 'coord-1' },
    });
    expect(shell._serverBusy).toBe(true);
    // A local-only merge omits busy and must not clear the server's live-job projection.
    harness._mergeCatalogRow(shell, { id: 'worker-busy', title: 'Renamed' });
    expect(shell._serverBusy).toBe(true);
    harness._mergeCatalogRow(shell, {
      id: 'worker-busy', title: 'Worker', msgCount: 1, createdAt: 1, updatedAt: 3, rev: 5, busy: true,
    });
    // An older revision cannot clear newer busy state.
    harness._mergeCatalogRow(shell, {
      id: 'worker-busy', title: 'Worker', msgCount: 1, createdAt: 1, updatedAt: 2, rev: 4, busy: false,
    });
    expect(shell._serverBusy).toBe(true);
    harness._mergeCatalogRow(shell, {
      id: 'worker-busy', title: 'Worker', msgCount: 1, createdAt: 1, updatedAt: 4, rev: 6, busy: false,
    });
    expect(shell._serverBusy).toBe(false);
  });
});
