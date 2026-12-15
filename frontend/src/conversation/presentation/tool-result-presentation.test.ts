/** Edit failures expose retained evidence without guessing that a patch ran. */
import { describe, expect, it, vi } from 'vitest';
import { handleToolCardClick, mountToolResourceOfferFields } from '../ui/tool-cards';
import { parseToolResourceReviewRequest } from './resource-review';
import { createToolResultPresentation } from './tool-result-presentation';

const { JSDOM } = await vi.importActual<{
  JSDOM: new (markup: string) => { window: Pick<Window, 'document' | 'close'> };
}>('jsdom');
const messages: Record<string, string> = {
  'tool.failed': 'failed',
  'tool.failedTip': 'Tool failed — did not complete successfully.',
  'tool.notStartedTip': 'The tool was not started. Expand the details to review the reason.',
  'tool.effectUnknown': 'Operation outcome unknown',
  'tool.editFailureUnavailable': 'Error details were not retained for this edit.',
  'tool.resultDeferred': 'Full output loads when expanded',
};
const presentation = createToolResultPresentation({
  translate: (key, ..._args) => messages[key] || key,
  writeGateRefusal: { resolveRefusal: () => null, renderNoticeHtml: () => '' },
});
const gatePresentation = createToolResultPresentation({
  translate: (key, ..._args) => messages[key] || key,
  writeGateRefusal: {
    resolveRefusal: (_round, metadata) =>
      (metadata as { refusal?: unknown }).refusal
        ? { kind: 'read_first', paths: ['AGENTS.md'], skipped: 0, proceeded: 0 }
        : null,
    renderNoticeHtml: () => '<aside class="ptool-gate-note">Read AGENTS.md first</aside>',
  },
});
const header = { iconHtml: '', queryHtml: 'Edit example.py', rootPillHtml: '', badgeHtml: 'failed' };
const summaries = Array.from({ length: 6 }, () => ({
  path: 'example.py', operation: 'replace', status: 'fail', detail: '',
}));
const round = { roundNum: 1, toolName: 'edit_file', status: 'error',
  toolArgs: { edits: summaries.map(() => ({ path: 'example.py', operation: 'replace', anchor: 'old', content: 'new' })) } };

function inspect(html: string, check: (document: Document) => void): void {
  const dom = new JSDOM(`<!doctype html><body>${html}</body>`);
  try { check(dom.window.document); } finally { dom.window.close(); }
}

it('renders a review action only for a command proven to have stopped before entry', () => {
  const workspace = 'tofu://workspace/reports/files/';
  const envelope = { code: 'workspace_execution_approval_required',
    review_request: { operation: 'enable_workspace_execution', workspace } };
  const command = {
    toolName: 'run_command', status: 'error', roundNum: 1, toolContent: JSON.stringify(envelope),
    executionEffect: { operationId: 'a'.repeat(32), state: 'not_started', recovery: 'reconcile', scope: 'attempt' },
  };
  const selector = '[data-tool-resource-review]';
  inspect(presentation.renderGenericResultHtml(command, {}, header), document => {
    expect(JSON.parse(document.querySelector(selector)?.getAttribute('data-tool-resource-review') || 'null')).toEqual(envelope.review_request);
    expect(document.querySelector(selector)?.textContent).toBe('devicesPage.change.review');
  });
  for (const other of [
    { ...command, status: 'done' },
    { ...command, executionEffect: undefined },
    { ...command, executionEffect: { ...command.executionEffect, state: 'returned' } },
    { ...command, toolName: 'read_file' },
    { ...command, toolContent: JSON.stringify({ ...envelope, review_request: {
      operation: 'enable_workspace_execution', workspace: 'https://example.test',
    } }) },
    { ...command, toolContent: '', _snapshotToolResult: { preview: command.toolContent, chars: 100 } },
  ]) {
    inspect(presentation.renderGenericResultHtml(other, {}, header), document => {
      expect(document.querySelector(selector)).toBeNull();
    });
  }
});

it('opens the same review from a completed placement check that requires execution approval', () => {
  const workspace = 'tofu://workspace/reports/files/';
  const execution = {
    state: 'approval_required', code: 'workspace_execution_approval_required',
    review_request: { operation: 'enable_workspace_execution', workspace },
  };
  const evidence = 'authorized_resource_placement';
  const placement = {
    toolName: 'resource_query', status: 'done', roundNum: 1,
    toolContent: JSON.stringify({ evidence, execution }),
  };
  const selector = '[data-tool-resource-review]';
  inspect(presentation.renderGenericResultHtml(placement, {}, header), document => {
    expect(JSON.parse(document.querySelector(selector)?.getAttribute('data-tool-resource-review') || 'null')).toEqual(execution.review_request);
  });
  for (const other of [
    { ...placement, toolName: 'read_files' },
    { ...placement, status: 'error' },
    { ...placement, toolContent: JSON.stringify({ execution }) },
    { ...placement, toolContent: JSON.stringify({ evidence, execution: { ...execution, run_command: {} } }) },
    { ...placement, toolContent: '', _snapshotToolResult: { preview: placement.toolContent, chars: 100 } },
  ]) {
    inspect(presentation.renderGenericResultHtml(other, {}, header), document => {
      expect(document.querySelector(selector)).toBeNull();
    });
  }
});

it('opens a page review only for an exact shared-route authorization requirement', () => {
  const endpoint = 'https://example.com/assets/install';
  const request = { operation: 'share_public_page', endpoint, paired_nodes: true, follow_delegated_providers: true };
  const network = { state: 'approval_required', reason: 'paired_audience_missing', target: endpoint, review_request: request };
  const result = { evidence: 'authorized_resource_placement', network };
  const placement = { toolName: 'resource_query', status: 'done', roundNum: 1, toolContent: JSON.stringify(result) };
  const selector = '[data-tool-resource-review]';
  inspect(presentation.renderGenericResultHtml(placement, {}, header), document => {
    expect(JSON.parse(document.querySelector(selector)?.getAttribute('data-tool-resource-review') || 'null')).toEqual(request);
    expect(document.querySelector('summary')?.textContent).toContain('tool.publicWebAudienceApprovalRequired');
  });
  for (const ineligible of [
    { ...network, state: 'network_unavailable' },
    { ...network, provider: 'paired' },
    { ...network, review_request: { ...request, operation: 'share_public_site' } },
    { ...network, target: 'javascript:alert(1)', review_request: { ...request, endpoint: 'javascript:alert(1)' } },
    { ...network, target: endpoint + '?token=query', review_request: { ...request, endpoint: endpoint + '?token=query' } },
    { ...network, review_request: { ...request, paired_nodes: undefined } },
    { ...network, target: 'https://example.com/other' },
  ]) {
    inspect(presentation.renderGenericResultHtml({ ...placement, toolContent: JSON.stringify({ ...result, network: ineligible }) }, {}, header), document => {
      expect(document.querySelector(selector)).toBeNull();
    });
  }
});

it('offers an audience change for an existing exact page without accepting a wider scope', () => {
  const endpoint = 'https://example.com/assets/install';
  const request = { operation: 'set_public_web_audience', endpoint, scope: 'page', paired_nodes: true };
  const network = { state: 'approval_required', reason: 'paired_audience_missing', target: endpoint,
    consumer: 'gpu-01', review_request: request };
  const render = (network: unknown) => presentation.renderGenericResultHtml({
    toolName: 'resource_query', status: 'done', roundNum: 1,
    toolContent: JSON.stringify({ evidence: 'authorized_resource_placement', network }),
  }, {}, header);
  const selector = '[data-tool-resource-review]';
  inspect(render(network), document => {
    expect(parseToolResourceReviewRequest(document.querySelector(selector)?.getAttribute('data-tool-resource-review') || undefined))
      .toEqual(request);
  });
  for (const invalid of [
    { ...network, review_request: { ...request, scope: 'site' } },
    { ...network, review_request: { ...request, paired_nodes: false } },
    { ...network, reason: 'share_missing' },
    { ...network, consumer: 'home' },
    { ...network, target: 'https://example.com/other' },
  ]) {
    inspect(render(invalid), document => expect(document.querySelector(selector)).toBeNull());
  }
});

it('uses the existing site providers for the exact paired page review', () => {
  const endpoint = 'https://example.com/docs';
  const request = { operation: 'share_public_page_from_site', endpoint, follow_delegated_providers: true };
  const network = { state: 'approval_required', reason: 'paired_audience_missing', target: endpoint,
    consumer: 'gpu-01', review_request: request };
  const render = (network: unknown) => presentation.renderGenericResultHtml({
    toolName: 'resource_query', status: 'done', roundNum: 1,
    toolContent: JSON.stringify({ evidence: 'authorized_resource_placement', network }),
  }, {}, header);
  const selector = '[data-tool-resource-review]';
  inspect(render(network), document => {
    const payload = document.querySelector(selector)?.getAttribute('data-tool-resource-review');
    expect(parseToolResourceReviewRequest(payload || undefined)).toEqual(request);
  });
  for (const invalid of [
    { ...network, consumer: 'home' },
    { ...network, target: 'https://example.com/other' },
    { ...network, review_request: { ...request, scope: 'site' } },
  ]) {
    inspect(render(invalid), document => expect(document.querySelector(selector)).toBeNull());
  }
});

it('only opens a service-access review for its inspected recipient', () => {
  const request = { operation: 'extend_named_service_access', service_id: 'tofu://service/reports',
    consumer: 'gpu-01', grant: 'a'.repeat(64) };
  const network = { state: 'approval_required', reason: 'consumer_access_missing',
    consumer: request.consumer, target: request.service_id, review_request: request };
  const render = (result: object) => presentation.renderGenericResultHtml({
    toolName: 'resource_query', status: 'done', roundNum: 1,
    toolContent: JSON.stringify({ evidence: 'authorized_resource_placement', network: result }),
  }, {}, header);
  const selector = '[data-tool-resource-review]';
  inspect(render(network), document => {
    expect(JSON.parse(document.querySelector(selector)?.getAttribute('data-tool-resource-review') || 'null')).toEqual(request);
  });
  inspect(render({ ...network, consumer: 'gpu-02' }), document => {
    expect(document.querySelector(selector)).toBeNull();
  });
  inspect(render({ ...network, review_request: { ...request, grant: 'unknown' } }), document => {
    expect(document.querySelector(selector)).toBeNull();
  });
});

it('opens the checked migration and only shows service approvals for its destination', () => {
  const address = 'tofu://workspace/reports/files/';
  const move = { operation: 'move_workspace', selection: {
    workspace: address, destination_node: 'backup', destination_directory: 'backup.reports',
    placement_digest: 'a'.repeat(64), workspace_exec: true,
  } };
  const dependency = (consumer: string) => {
    const request = { operation: 'extend_named_service_access', service_id: 'tofu://service/reports',
      consumer, grant: 'b'.repeat(64) };
    return { state: 'approval_required', reason: 'consumer_access_missing',
      target: request.service_id, consumer, review_request: request };
  };
  const matching = dependency('backup');
  const preview = {
    workspace_name: 'Reports <2026>', address, source: { name: 'Primary' },
    destination: { node: 'backup', name: 'Backup' }, review_request: move,
    network: { state: 'approval_required', service_reviews: [dependency('source'), matching, matching] },
  };
  const render = (workspace_move: object, status = 'done') => presentation.renderGenericResultHtml({
    toolName: 'resource_query', status, roundNum: 3, _deferToolResultBody: true,
    toolContent: JSON.stringify({ evidence: 'proposed_workspace_move', workspace_move }),
  }, {}, header);
  const selector = '[data-tool-resource-review]';
  inspect(`<div data-turn-id="turn-1">${render(preview)}</div>`, document => {
    expect(document.querySelector('summary')?.textContent).toContain('Reports <2026> · Primary → Backup');
    const buttons = [...document.querySelectorAll<HTMLButtonElement>(selector)];
    expect(buttons.map(button => parseToolResourceReviewRequest(button.dataset.toolResourceReview)))
      .toEqual([matching.review_request, move]);
    const open = vi.fn().mockResolvedValue(undefined);
    handleToolCardClick({
      target: buttons[1], preventDefault: vi.fn(), stopPropagation: vi.fn(),
    } as unknown as Event, vi.fn(), open, 'conversation-1');
    expect(open).toHaveBeenCalledWith(move, expect.any(Function), {
      conversation_id: 'conversation-1', turn_id: 'turn-1', round: 3,
    });
  });
  const { review_request: _moveRequest, ...candidate } = preview;
  const recheck = { workspace_move: move.selection, runtimes: [], services: { REPORTS: 'tofu://service/reports' } };
  const pending = { ...candidate, source: { node: 'primary', name: 'Primary' }, state: 'network_approval_required', recheck };
  inspect(`<div data-turn-id="turn-1">${render(pending)}</div>`, document => {
    expect(document.querySelector('summary')?.textContent).toContain('Reports <2026> · Primary → Backup');
    const actions = [...document.querySelectorAll<HTMLButtonElement>(selector)];
    expect(actions.map(action => parseToolResourceReviewRequest(action.dataset.toolResourceReview)))
      .toEqual([matching.review_request]);
    const open = vi.fn().mockResolvedValue(undefined);
    handleToolCardClick({
      target: actions[0], preventDefault: vi.fn(), stopPropagation: vi.fn(),
    } as unknown as Event, vi.fn(), open, 'conversation-1');
    expect(open).toHaveBeenCalledWith(matching.review_request, expect.any(Function), {
      conversation_id: 'conversation-1', turn_id: 'turn-1', round: 3,
    }, recheck);
  });
  inspect(render({ ...pending, recheck: { ...recheck, workspace_move: { ...move.selection, destination_node: 'elsewhere' } } }),
    document => {
      expect(document.querySelector(selector)).not.toBeNull();
      expect(document.querySelector('[data-tool-workspace-move-recheck]')).toBeNull();
    });
  for (const inconsistent of [
    { ...pending, review_request: move },
    { ...pending, destination: { node: 'wrong', name: 'Wrong' } },
    { ...pending, network: { ...pending.network, service_reviews: [dependency('source')] } },
  ]) {
    inspect(render(inconsistent), document => expect(document.querySelector(selector)).toBeNull());
  }
  inspect(render({ ...preview, destination: { node: 'wrong', name: 'Wrong' } }), document => {
    expect(document.querySelector(selector)).toBeNull();
  });
  inspect(render(preview, 'error'), document => {
    expect(document.querySelector(selector)).toBeNull();
  });
  expect(parseToolResourceReviewRequest(JSON.stringify({
    operation: 'approve_command_access', changes: [move, matching.review_request],
  }))).toBeNull();
});

it('groups distinct workspace and service reviews into one approval from a preflight', () => {
  const workspaceRequest = { operation: 'enable_workspace_execution', workspace: 'tofu://workspace/reports/files/' };
  const pageReview = (target: string) => ({ state: 'approval_required', reason: 'share_missing', target,
    review_request: { operation: 'share_public_page', endpoint: target, follow_delegated_providers: true } });
  const first = pageReview('https://example.com/first');
  const existing = 'https://example.com/existing';
  const second = { state: 'approval_required', reason: 'paired_audience_missing', target: existing,
    consumer: 'gpu-01', review_request: { operation: 'set_public_web_audience', endpoint: existing, scope: 'page', paired_nodes: true } };
  const serviceRequest = { operation: 'share_named_service', service_id: 'tofu://service/reports',
    paired_nodes: true, offer_digest: 'a'.repeat(64) };
  const named = { state: 'approval_required', reason: 'share_missing', consumer: 'gpu-01',
    target: serviceRequest.service_id, review_request: serviceRequest };
  const execution = { state: 'approval_required', code: 'workspace_execution_approval_required',
    review_request: workspaceRequest, service_reviews: [first, second, first, named] };
  const result = { evidence: 'authorized_resource_placement', execution, network: second };
  const placement = { toolName: 'resource_query', status: 'done', roundNum: 1, _deferToolResultBody: true,
    toolContent: JSON.stringify(result) };
  const selector = '[data-tool-resource-review]';
  inspect(presentation.renderGenericResultHtml(placement, {}, header), document => {
    expect(document.querySelector('details')?.open).toBe(false);
    const buttons = [...document.querySelectorAll(selector)];
    expect(buttons).toHaveLength(1);
    const changes = [workspaceRequest, second.review_request, first.review_request, serviceRequest];
    expect(parseToolResourceReviewRequest(buttons[0].getAttribute('data-tool-resource-review') || undefined)).toEqual({
      operation: 'approve_command_access',
      changes,
    });
    expect(parseToolResourceReviewRequest(JSON.stringify({
      operation: 'approve_command_access',
      changes: [...changes, { operation: 'register_ssh', host: 'unreviewed.example' }],
    }))).toBeNull();
    expect(parseToolResourceReviewRequest(JSON.stringify({
      operation: 'approve_command_access',
      changes: [workspaceRequest, { ...serviceRequest, offer_digest: 'invalid' }],
    }))).toBeNull();
    const listed = document.querySelector('.ptool-artifact-request')?.textContent;
    expect(listed).toContain(first.target);
    expect(listed).toContain(existing);
    expect(listed).toContain(serviceRequest.service_id);
    expect(buttons[0].closest('summary')).not.toBeNull();
  });
  const runnable = { ...result, execution: { ...execution, run_command: { cwd: workspaceRequest.workspace } } };
  inspect(presentation.renderGenericResultHtml({ ...placement, toolContent: JSON.stringify(runnable) }, {}, header), document => {
    expect(document.querySelector(selector)).toBeNull();
  });
});

it('renders Home-only public read reviews alongside successful batch output', () => {
  const endpoint = 'https://example.com/missing';
  const request = { operation: 'share_public_page', endpoint, follow_delegated_providers: true };
  const review = { state: 'approval_required', reason: 'share_missing', target: endpoint, consumer: 'home', review_request: request };
  const result = { code: 'public_web_approval_required', state: 'approval_required',
    service_reviews: [review, review], output: 'An independently fetched passage.' };
  const round = { toolName: 'web_fetch', status: 'done', roundNum: 1, toolContent: JSON.stringify(result) };
  const selector = '[data-tool-resource-review]';
  inspect(presentation.renderGenericResultHtml(round, {}, header), document => {
    const buttons = document.querySelectorAll(selector);
    expect(buttons).toHaveLength(1);
    expect(JSON.parse(buttons[0].getAttribute('data-tool-resource-review') || 'null')).toEqual(request);
    expect(document.querySelector('.ptool-result-body')?.textContent).toContain(result.output);
    expect(document.querySelector('.ptool-result-body')?.textContent).not.toContain('service_reviews');
  });
  for (const other of [
    { ...round, toolName: 'web_search' },
    { ...round, status: 'running' },
    { ...round, toolContent: 'URL: https://example.com/\n\n' + round.toolContent },
    { ...round, toolContent: JSON.stringify({ ...result, service_reviews: [{ ...review, consumer: 'paired' }] }) },
    { ...round, toolContent: JSON.stringify({ ...result, service_reviews: [{ ...review, review_request: { ...request, paired_nodes: true } }] }) },
  ]) {
    inspect(presentation.renderGenericResultHtml(other, {}, header), document => {
      expect(document.querySelector(selector)).toBeNull();
    });
  }
});

it('offers declared service reviews only when the command was refused before entry', () => {
  const page = 'https://example.com/required';
  const request = { operation: 'share_public_page', endpoint: page, follow_delegated_providers: true };
  const result = { code: 'command_service_approval_required', state: 'approval_required', service_reviews: [
    { state: 'approval_required', reason: 'share_missing', target: page, review_request: request },
  ] };
  const command = { toolName: 'run_command', status: 'error', roundNum: 1, toolContent: JSON.stringify(result),
    executionEffect: { operationId: 'a'.repeat(32), state: 'not_started', recovery: 'reconcile', scope: 'attempt' } };
  const selector = '[data-tool-resource-review]';
  inspect(presentation.renderGenericResultHtml(command, {}, header), document => {
    expect(JSON.parse(document.querySelector(selector)?.getAttribute('data-tool-resource-review') || 'null')).toEqual(request);
  });
  for (const other of [
    { ...command, executionEffect: undefined },
    { ...command, executionEffect: { ...command.executionEffect, state: 'returned' } },
    { ...command, toolContent: JSON.stringify({ ...result, code: 'some_other_error' }) },
    { ...command, toolContent: 'Workspace command was refused: ' + command.toolContent },
  ]) {
    inspect(presentation.renderGenericResultHtml(other, {}, header), document => {
      expect(document.querySelector(selector)).toBeNull();
    });
  }
});

describe('batch edit failure evidence', () => {
  it.each(['text', 'sparse projection'] as const)('keeps a whole-call %s error with six empty summaries', format => {
    const reason = 'Error: write refused before edit outcomes\n<script>unsafe()</script>';
    const value = { ...round, toolContent: format === 'text' ? reason : JSON.stringify({ status: 'error', summary: reason }) };
    const metadata = { editSummaries: summaries };
    const before = JSON.stringify([value, metadata]);
    const html = presentation.renderWriteResultHtml(value, metadata, header);
    inspect(html, document => {
      const rows = document.querySelectorAll('.ptool-batch-fail');
      expect(rows).toHaveLength(6);
      for (const row of rows) {
        expect(row.querySelector('.ptool-batch-fail-detail')?.textContent).toBe(reason);
      }
      expect(document.querySelector('.ptool-batch-done-header')?.textContent).not.toContain('write refused');
      expect(document.querySelector('.ptool-batch-done-header .ptool-batch-fail-reason')).toBeNull();
      expect(document.querySelector('script, .bdiff-block')).toBeNull();
    });
    expect(JSON.stringify([value, metadata])).toBe(before);
  });

  it('prefers Rust-projected editOutcomes and keeps multiline recovery evidence', () => {
    const value = {
      ...round,
      editOutcomes: [{
        index: 1,
        ok: false,
        path: 'example.py',
        operation: 'replace',
        errorKind: 'match-not-found',
        message: 'Anchor missing\nMost similar block: <unsafe>',
        body: 'example.py [replace] [match-not-found]: Anchor missing\nMost similar block: <unsafe>',
      }],
    };
    const html = presentation.renderWriteResultHtml(value, { editSummaries: [{ ...summaries[0], detail: 'STALE DETAIL' }] }, header);
    inspect(html, document => {
      expect(document.querySelector('.ptool-edit-kind')?.textContent).toBe('match-not-found');
      expect(document.querySelector('.ptool-batch-fail-detail')?.textContent).toContain('Most similar block: <unsafe>');
      expect(document.body.textContent).not.toContain('STALE DETAIL');
      expect(document.querySelector('unsafe, .bdiff-block')).toBeNull();
    });
  });

  it('keeps atomic SKIP rows before and after FAIL from Rust-projected editOutcomes', () => {
    const reasons = [
      'Not applied because atomic preflight failed.\nRecovery: retry the first edit.',
      'Anchor missing\nMost similar block: <unsafe>',
      'Not applied because atomic preflight failed.\n<script>unsafe()</script>',
    ];
    const operations = ['insert_before', 'replace', 'insert_after'];
    const editSummaries = reasons.map((_, index) => ({
      path: `${index + 1}.py`, operation: operations[index], description: `Change ${index + 1}`,
      status: 'fail', skipped: index !== 1, detail: 'STALE DETAIL',
    }));
    const editOutcomes = reasons.map((reason, index) => ({
      index: index + 1,
      ok: false,
      path: `${index + 1}.py`,
      operation: operations[index],
      ...(index === 1 ? { errorKind: 'match-not-found' } : {}),
      message: reason,
      body: `${index + 1}.py [${operations[index]}]${index === 1 ? ' [match-not-found]' : ''}: ${reason}`,
    }));
    const value = { ...round, editOutcomes };
    const metadata = { editSummaries };
    const before = JSON.stringify([value, metadata]);
    inspect(presentation.renderWriteResultHtml(value, metadata, header), document => {
      const rows = [...document.querySelectorAll('.ptool-batch-done-edit')];
      expect(rows.map(row => row.querySelector('.ptool-batch-idx')?.textContent)).toEqual(['1', '2', '3']);
      rows.forEach((row, index) => {
        expect(row.classList.contains('ptool-batch-fail')).toBe(true);
        expect(row.querySelector('.ptool-batch-desc')?.textContent).toBe(`Change ${index + 1}`);
        expect(row.querySelector('.ptool-op')?.textContent).toBe(operations[index]);
        const detail = row.querySelector('.ptool-batch-fail-detail')?.textContent;
        expect(detail).toContain(reasons[index]);
        reasons.forEach((reason, otherIndex) => {
          if (otherIndex !== index) expect(detail).not.toContain(reason);
        });
      });
      expect(document.querySelectorAll('.ptool-edit-kind')).toHaveLength(1);
      expect(rows[1].querySelector('.ptool-edit-kind')?.textContent).toBe('match-not-found');
      expect(document.querySelector('script, unsafe, .ptool-batch-ok, .bdiff-block')).toBeNull();
      expect(document.body.textContent).not.toContain('STALE DETAIL');
    });
    expect(JSON.stringify([value, metadata])).toBe(before);
  });

  it.each(['error', 'done'] as const)('separates SKIP evidence from FAIL and OK in %s batches', status => {
    const reasons = ['Anchor missing\nRecovery: read current content.', 'Not applied because atomic preflight failed.'];
    const value = {
      ...round,
      status,
      editOutcomes: [
        { index: 1, ok: false, path: 'example.py', operation: 'replace', errorKind: 'match-not-found', message: reasons[0], body: `example.py [replace] [match-not-found]: ${reasons[0]}` },
        { index: 2, ok: false, path: 'example.py', operation: 'replace', message: reasons[1], body: `example.py [replace]: ${reasons[1]}` },
        { index: 3, ok: true, path: 'example.py', operation: 'replace', message: 'changed', body: 'example.py [replace]: changed' },
      ],
    };
    const metadata = { editSummaries: [
      { ...summaries[0], detail: 'STALE FAILURE' },
      { ...summaries[0], skipped: true, detail: 'STALE SKIP' },
      { ...summaries[0], status: 'ok' },
    ] };
    inspect(presentation.renderWriteResultHtml(value, metadata, header), document => {
      const failed = [...document.querySelectorAll('.ptool-batch-fail')];
      expect(failed.map(row => row.querySelector('.ptool-batch-idx')?.textContent)).toEqual(['1', '2']);
      failed.forEach((row, index) => {
        expect(row.querySelector('.ptool-batch-fail-detail')?.textContent).toContain(reasons[index]);
        expect(row.textContent).not.toContain(reasons[1 - index]);
        expect(row.querySelector('.bdiff-block')).toBeNull();
      });
      expect(document.querySelectorAll('.ptool-batch-ok')).toHaveLength(1);
      expect(document.querySelector('.ptool-batch-ok .ptool-batch-idx')?.textContent).toBe('3');
      expect(document.body.textContent).not.toContain('STALE');
    });
  });

  it('states missing evidence instead of emitting empty failed disclosures', () => {
    inspect(presentation.renderWriteResultHtml(round, { editSummaries: summaries }, header), document => {
      const bodies = document.querySelectorAll('.ptool-batch-fail-detail');
      expect(bodies).toHaveLength(6);
      for (const body of bodies) expect(body.textContent).toBe(messages['tool.editFailureUnavailable']);
    });
  });

  it('lets a rendered gate notice replace fabricated missing-evidence rows', () => {
    const metadata = {
      refusal: { kind: 'read_first', paths: ['AGENTS.md'] },
      editSummaries: [{
        path: 'AGENTS.md', status: 'fail', operation: 'replace', detail: '',
      }],
    };
    const value = { ...round, toolArgs: { edits: [{ path: 'AGENTS.md', operation: 'replace' }] } };
    inspect(gatePresentation.renderWriteResultHtml(value, metadata, header), document => {
      expect(document.querySelector('.ptool-gate-note')).not.toBeNull();
      expect(document.querySelector('.ptool-batch-fail')).not.toBeNull();
      expect(document.querySelectorAll('.ptool-batch-fail-detail')).toHaveLength(0);
      expect(document.querySelector('.ptool-batch-fail-reason')).toBeNull();
      expect(document.body.textContent).not.toContain(messages['tool.editFailureUnavailable']);
    });
  });

  it.each(['error', 'done'] as const)('connects historical %s batches to the existing lazy result loader', status => {
    const value = { ...round, status, _snapshotToolResult: { preview: 'Error preview', chars: 4096 } };
    const html = presentation.renderWriteResultHtml(value, { editSummaries: summaries }, header);
    inspect(html, document => {
      const disclosure = document.querySelector('details[data-lazy-tool-result]');
      expect(disclosure?.querySelector('.ptool-result-body')).not.toBeNull();
      expect(disclosure?.querySelector('.ptool-batch-done-list')).not.toBeNull();
      expect(disclosure?.textContent).toContain(messages['tool.resultDeferred']);
      expect(document.querySelector('.bdiff-block')).toBeNull();
    });
  });

  it('bounds displayed and hover error text', () => {
    const html = presentation.renderWriteResultHtml({ ...round, toolContent: 'Error: ' + 'x'.repeat(12000) }, { editSummaries: summaries }, header);
    inspect(html, document => {
      expect(document.querySelector('.ptool-batch-fail-detail')!.textContent!.length).toBeLessThanOrEqual(2001);
      expect(document.querySelector('.ptool-batch-fail-reason')!.getAttribute('title')!.length).toBeLessThanOrEqual(4000);
    });
  });
});

it('renders per-edit failures of a partial batch from Rust-projected editOutcomes', () => {
  const value = {
    ...round,
    status: 'done',
    editOutcomes: [
      {
        index: 1,
        ok: false,
        path: 'example.py',
        operation: 'replace',
        message: 'Retained partial error\nMost similar block: <unsafe>\nRecovery: read current content',
        body: 'example.py [replace]: Retained partial error\nMost similar block: <unsafe>\nRecovery: read current content',
      },
      {
        index: 2,
        ok: false,
        path: 'example.py',
        operation: 'replace',
        message: 'Separate failure',
        body: 'example.py [replace]: Separate failure',
      },
    ],
  };
  inspect(presentation.renderWriteResultHtml(value, { editSummaries: summaries.slice(0, 2) }, header), document => {
    const bodies = document.querySelectorAll('.ptool-batch-fail-detail');
    expect(bodies[0].textContent).toContain('Retained partial error');
    expect(bodies[0].textContent).toContain('Most similar block: <unsafe>\nRecovery: read current content');
    expect(bodies[0].textContent).not.toContain('Separate failure');
    expect(bodies[1].textContent).toContain('Separate failure');
    expect(document.querySelector('unsafe, .bdiff-block')).toBeNull();
  });
});

it('exposes a workspace-busy refusal without inventing edit execution', () => {
  const reason = 'Error [workspace-busy]: Workspace write is active: /workspaces/shared. '
    + 'No edits applied; retry after the writer finishes.';
  const value = { ...round, toolContent: JSON.stringify({ status: 'error', summary: reason }) };
  inspect(presentation.renderWriteResultHtml(value, { editSummaries: summaries }, header), document => {
    expect(document.querySelectorAll('.ptool-batch-fail-detail')).toHaveLength(6);
    expect(document.querySelector('.ptool-batch-fail-detail')?.textContent).toBe(reason);
    expect(document.querySelector('.ptool-batch-done-header')?.textContent).not.toContain('workspace-busy');
    expect(document.querySelector('.ptool-batch-ok, .bdiff-block')).toBeNull();
  });
});

describe('generic failed result evidence', () => {
  const reason = 'experiment has not run yet <img src=x onerror=alert(1)>';
  const raw = JSON.stringify({ status: 'error', summary: 'MCP Error: ' + JSON.stringify({
    ok: false, error: reason, error_detail: { message: reason }, nextCursor: 'trq1.private',
  }), artifactRef: 'tool-result:private' });
  it.each(['object', 'results', 'reload', 'first paint'] as const)('preserves %s authority safely', format => {
    const value = { toolName: 'historical_mcp', status: 'error', roundNum: 9,
      ...(format === 'object' ? { toolContent: JSON.parse(raw) }
        : format === 'results' ? { results: [{ content: raw }] }
        : format === 'reload' ? { _snapshotToolResult: { preview: raw, chars: raw.length + 1000 } }
        : { toolContent: raw, _deferToolResultBody: true }) };
    const before = JSON.stringify(value);
    inspect(presentation.renderGenericResultHtml(value, {}, header), document => {
      const details = document.querySelector('details')!;
      expect(details.hasAttribute('open')).toBe(false);
      expect(document.querySelectorAll('details')).toHaveLength(1);
      const summary = details.querySelector('summary')!;
      expect(summary.textContent).toContain(reason);
      expect(summary.textContent).not.toContain('trq1.private');
      expect(summary.textContent).not.toContain('tool-result:private');
      expect(summary.querySelector('[title]')).toBeNull();
      expect(document.querySelector('img, script')).toBeNull();
      if (format === 'reload') expect(details.hasAttribute('data-lazy-tool-result')).toBe(true);
      if (format === 'first paint') expect(details.querySelector('[data-deferred-tool-body]')).not.toBeNull();
      else expect(details.querySelector('.ptool-result-body')?.textContent).toContain('trq1.private');
    });
    expect(JSON.stringify(value)).toBe(before);
  });
});

describe('command admission and uncertain result summaries', () => {
  it('shows the admission cause rather than the embedded command JSON', () => {
    const raw = JSON.stringify({ code: 'tool_execution_failed', status: 'error', retryable: false,
      message: 'Error: tool "run_command" execution failed with CommandAdmissionRefusal: '
        + 'Error [git-inspection-preparation]: Git worktree lifecycle requires literal operands. '
        + 'Command was not started.. Arguments received: {"command":"git worktree remove \\"$WT\\""}',
      nextAction: 'Do not repeat the same call.' });
    const round = { toolName: 'run_command', status: 'error', roundNum: 103,
      executionEffect: { operationId: 'a'.repeat(32), state: 'not_started', recovery: 'reconcile', scope: 'attempt' },
      toolContent: raw };
    inspect(presentation.renderGenericResultHtml(round, {}, header), document => {
      const summary = document.querySelector('summary')!;
      expect(summary.textContent).toContain('Git worktree lifecycle requires literal operands. Command was not started.');
      expect(summary.textContent).not.toContain('Arguments received');
      expect(summary.textContent).not.toContain('nextAction');
      expect(document.querySelector('details')!.open).toBe(false);
      expect(document.querySelector('.ptool-result-body')?.textContent).toContain('Arguments received');
      expect(document.querySelector('.ptool-result-body')?.textContent).toContain('nextAction');
    });
  });

  it.each(['not_started', 'unknown'] as const)('preserves %s on live and deferred cards', state => {
    const raw = JSON.stringify({ code: state === 'unknown' ? 'tool_effect_unknown' : 'tool_execution_failed',
      status: 'error', retryable: false,
      message: 'WorkspaceBusyError: Workspace tree lifecycle write is active [holder: pid=123] Arguments: {"command":"git status"}',
    });
    for (const deferred of [false, true]) {
      const value = { toolName: 'run_command', status: 'error', roundNum: 28,
        executionEffect: { operationId: 'a'.repeat(32), state, recovery: 'reconcile', scope: 'attempt' },
        ...(deferred ? { _snapshotToolResult: { preview: raw, chars: raw.length + 1000 } } : { toolContent: raw }) };
      const before = JSON.stringify(value);
      inspect(presentation.renderGenericResultHtml(value, {}, header), document => {
        const summary = document.querySelector('summary')!;
        // The unknown state is named once, by the header chip (not part of
        // this fixture's header) and explained by the effect notice.
        if (state === 'not_started') expect(summary.textContent).toContain(messages['tool.notStartedTip']);
        else expect(summary.querySelector('.ptool-artifact-failure')).toBeNull();
        expect(document.querySelector('details')!.dataset.toolFailureEvidence).toBe('collapsed');
        expect(summary.textContent).not.toContain(messages['tool.failedTip']);
        expect(summary.textContent).not.toContain('pid=123');
        expect(document.querySelector('details')!.open).toBe(false);
        if (!deferred) expect(document.querySelector('.ptool-result-body')?.textContent).toContain('WorkspaceBusyError');
      });
      expect(JSON.stringify(value)).toBe(before);
    }
  });

  it('does not call a completed command a failed tool when its program exits nonzero', () => {
    const output = '$ sqlite3 app.db "select queue_id, kind, conv_id from jobs"\n'
      + 'Error: in prepare, no such column: queue_id\n'
      + '  select queue_id, kind, conv_id from jobs\n'
      + '[exit code: 1]\n'
      + '[outcome: {"timed_out":false,"cancelled":false,"exit_code":1,"signal":null,"error_kind":"nonzero_exit"}]';
    const value = { toolName: 'run_command', status: 'error', roundNum: 12,
      executionEffect: { operationId: 'a'.repeat(32), state: 'returned', recovery: 'reconcile', scope: 'attempt' },
      toolContent: output };
    const before = JSON.stringify(value);
    inspect(presentation.renderGenericResultHtml(value, {}, header), document => {
      const summary = document.querySelector('summary')!;
      expect(summary.textContent).not.toContain(messages['tool.failedTip']);
      expect(summary.querySelector('.ptool-error-reason')).toBeNull();
      // The program's own error stays as folded evidence, verbatim.
      expect(document.querySelector('.ptool-result-body')?.textContent).toContain('no such column: queue_id');
      expect(document.querySelector('.ptool-result-body')?.textContent).toContain('[exit code: 1]');
    });
    expect(JSON.stringify(value)).toBe(before);
  });

  it('shows the operation reason a returned tool reported, without the generic tool-failure tip', () => {
    const value = { toolName: 'run_command', status: 'error', roundNum: 13,
      executionEffect: { operationId: 'a'.repeat(32), state: 'returned', recovery: 'reconcile', scope: 'attempt' },
      toolContent: 'Error: referenced file does not exist: missing.py' };
    inspect(presentation.renderGenericResultHtml(value, {}, header), document => {
      const summary = document.querySelector('summary')!;
      expect(summary.textContent).toContain('referenced file does not exist: missing.py');
      expect(summary.textContent).not.toContain(messages['tool.failedTip']);
    });
  });

  it('keeps the generic tool-failure tip for legacy error rounds without effect evidence', () => {
    const value = { toolName: 'run_command', status: 'error', roundNum: 14,
      toolContent: '$ false\n[exit code: 1]\n[outcome: {"timed_out":false,"exit_code":1}]' };
    inspect(presentation.renderGenericResultHtml(value, {}, header), document => {
      expect(document.querySelector('summary')!.textContent).toContain(messages['tool.failedTip']);
    });
  });

  it("puts a registered presenter's plain reason in the header and keeps the raw error in the body", () => {
    const raw = JSON.stringify({ error: 'result_revision 2814 is stale, the current result_revision is 2815',
      code: 'result_revision_changed', execution_started: false });
    const round = { toolName: 'review_project_work', status: 'error', roundNum: 7, toolContent: raw };
    inspect(presentation.renderGenericResultHtml(round, {}, { ...header, failureText: 'Not recorded: the result changed.' }), document => {
      const reason = document.querySelector('summary .ptool-error-reason')!;
      expect(reason.textContent).toBe('Not recorded: the result changed.');
      expect(document.querySelector('summary')!.textContent).not.toContain('result_revision_changed');
      expect(document.querySelector('.ptool-result-body')?.textContent).toContain('result_revision 2814');
    });
  });
});

it('requires an endpoint choice in chat before opening one grouped approval', () => {
  const workspace = { operation: 'enable_workspace_execution', workspace: 'tofu://workspace/reports/files/' };
  const service = { operation: 'share_named_service', service_id: 'tofu://service/catalog', paired_nodes: true };
  const choices = [
    { endpoint: 'https://catalog.example/first', review_request: { ...service, offer_digest: 'a'.repeat(64) } },
    { endpoint: 'tcp://catalog.example:9000', review_request: { ...service, offer_digest: 'b'.repeat(64) } },
  ];
  const item = { state: 'approval_required', reason: 'service_offer_choice_required', consumer: 'node-1',
    target: service.service_id, offer_choices: choices };
  const output = { evidence: 'authorized_resource_placement', execution: {
    state: 'approval_required', code: 'workspace_execution_approval_required',
    review_request: workspace, service_reviews: [item],
  } };
  const render = (result: unknown, toolName = 'resource_query') => presentation.renderGenericResultHtml({
    toolName, status: 'done', roundNum: 4, _deferToolResultBody: true, toolContent: JSON.stringify(result),
  }, {}, header);
  const selector = '[data-tool-resource-offer-review]';
  inspect('<article data-turn-id="turn">' + render(output) + '</article>', document => {
    expect(document.querySelector('[data-tool-resource-review]')).toBeNull();
    mountToolResourceOfferFields(document);
    const select = document.querySelector<HTMLSelectElement>('select')!;
    expect([...select.options].slice(1).map(option => option.text)).toEqual(choices.map(choice => choice.endpoint));
    expect(select.value).toBe('');
    const open = vi.fn().mockResolvedValue(undefined);
    const button = document.querySelector<HTMLButtonElement>(selector)!;
    button.addEventListener('click', event => handleToolCardClick(event, vi.fn(), open, 'conversation'));
    button.click();
    expect(open).not.toHaveBeenCalled();
    select.selectedIndex = 2;
    button.click();
    expect(open).toHaveBeenCalledExactlyOnceWith({
      operation: 'approve_command_access', changes: [workspace, choices[1].review_request],
    }, expect.any(Function), { conversation_id: 'conversation', turn_id: 'turn', round: 4 });
  });
  inspect(render(output, 'run_command'), document => expect(document.querySelector(selector)).toBeNull());
  const malformed = { ...item, offer_choices: [choices[0], { ...choices[1], review_request: service }] };
  inspect(render({ evidence: output.evidence, network: malformed }), document =>
    expect(document.querySelector(selector)).toBeNull());
});

it('offers pinned Home-only named HTTP reviews for reads and downloads', () => {
  const service = 'tofu://service/catalog';
  const request = { operation: 'share_named_service', service_id: service, offer_digest: 'a'.repeat(64) };
  const review = { state: 'approval_required', reason: 'share_missing', consumer: 'home',
    target: service, review_request: request };
  const envelope = { code: 'web_read_approval_required', state: 'approval_required',
    output: 'The service requires approval.', service_reviews: [review] };
  const render = (toolName: string, result: unknown) => presentation.renderGenericResultHtml({
    toolName, status: 'error', roundNum: 1, toolContent: JSON.stringify(result),
  }, {}, header);
  const selector = '[data-tool-resource-review]';
  for (const name of ['web_fetch', 'download_file']) {
    inspect(render(name, envelope), document => {
      expect(parseToolResourceReviewRequest(document.querySelector(selector)?.getAttribute('data-tool-resource-review') || undefined))
        .toEqual(request);
    });
  }
  for (const item of [
    { ...review, consumer: 'other', review_request: { ...request, paired_nodes: true } },
    { ...review, review_request: { ...request, offer_digest: undefined } },
  ]) {
    inspect(render('web_fetch', { ...envelope, service_reviews: [item] }), document =>
      expect(document.querySelector(selector)).toBeNull());
  }
});

it('offers one explicit scope choice for several pages with the same approved site', () => {
  const target = 'https://downloads.example/';
  const pages = ['docs', 'asset'].map(path => ({
    operation: 'share_public_page_from_site', endpoint: target + path, follow_delegated_providers: true,
  }));
  const site = { operation: 'set_public_web_audience', scope: 'site', endpoint: target, paired_nodes: true };
  const workspace = { operation: 'enable_workspace_execution', workspace: 'tofu://workspace/reports/files/' };
  const choice = { state: 'approval_required', reason: 'site_access_choice_required', consumer: 'node-1',
    target, review_choices: { pages, site } };
  const selector = '[data-tool-resource-offer-review]';
  const render = (item: unknown, status = 'done') => presentation.renderGenericResultHtml({
    toolName: 'resource_query', status, roundNum: 3, _deferToolResultBody: true, toolContent: JSON.stringify({
      evidence: 'authorized_resource_placement',
      network: { state: 'approval_required', reason: 'paired_audience_missing', consumer: 'node-1',
        target: pages[0].endpoint, review_request: pages[0] },
      execution: {
        state: 'approval_required', code: 'workspace_execution_approval_required',
        review_request: workspace, service_reviews: [item],
      },
    }),
  }, {}, header);
  for (const [selected, changes] of [[1, [workspace, ...pages]], [2, [workspace, site]]] as const) {
    inspect(render(choice), document => {
      mountToolResourceOfferFields(document);
      const select = document.querySelector<HTMLSelectElement>('select')!;
      expect([...select.options].slice(1).map(option => option.text)).toEqual([
        'tool.shareRequestedPages', 'tool.shareEntireSite',
      ]);
      const open = vi.fn().mockResolvedValue(undefined);
      const button = document.querySelector<HTMLButtonElement>(selector)!;
      button.addEventListener('click', event => handleToolCardClick(event, vi.fn(), open));
      button.click();
      expect(open).not.toHaveBeenCalled();
      select.selectedIndex = selected;
      button.click();
      expect(open).toHaveBeenCalledOnce();
      expect(open.mock.calls[0][0]).toEqual({ operation: 'approve_command_access', changes });
    });
  }
  const unrelated = { ...pages[1], endpoint: 'https://different.example/asset' };
  for (const item of [
    { ...choice, review_choices: { site, pages: [pages[0], unrelated] } },
    { ...choice, review_choices: { site: { ...site, endpoint: 'https://different.example/' }, pages } },
    { ...choice, review_choices: { site, pages: [pages[0], pages[0]] } },
  ]) {
    inspect(render(item), document => expect(document.querySelector(selector)).toBeNull());
  }
});
