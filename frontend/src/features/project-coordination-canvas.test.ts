// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';

vi.mock('../i18n', () => ({
  t: (key: string, values?: Record<string, unknown>) => key + (values ? JSON.stringify(values) : ''),
}));

import { createCoordinationCanvas } from './project-coordination-canvas';
import type { CoordinationGraph } from './project-coordination-graph';

function makeGraph(statusA: 'running' | 'completed', elapsedMs?: number): CoordinationGraph {
  return {
    nodes: [
      { id: 'coordinator:c', kind: 'coordinator', title: '', conversationId: 'c' },
      {
        id: 'assignment:a',
        kind: 'task',
        title: 'Build parser',
        conversationId: 'w-a',
        status: statusA,
        summary: statusA === 'completed' ? 'Parser built' : 'Compiling',
        elapsedMs,
      },
      {
        id: 'assignment:b',
        kind: 'task',
        title: 'Run verifier',
        conversationId: 'w-b',
        status: 'blocked',
        summary: 'Waiting on parser',
      },
    ],
    edges: [
      { from: 'coordinator:c', to: 'assignment:a', kind: 'dispatch' },
      { from: 'coordinator:c', to: 'assignment:b', kind: 'dispatch' },
      { from: 'assignment:a', to: 'assignment:b', kind: 'dependency', status: 'waiting_delivery' },
    ],
    source: 'assignments',
    assignmentsUnavailable: false,
    truncated: false,
    total: 2,
    completed: statusA === 'completed' ? 1 : 0,
    delivered: 0,
    counts: {
      queued: 0,
      waiting: 0,
      running: statusA === 'running' ? 1 : 0,
      completed: statusA === 'completed' ? 1 : 0,
      failed: 0,
      cancelled: 0,
      blocked: 1,
      unknown: 0,
    },
  };
}

describe('project-coordination-canvas keyed live DAG', () => {
  it('reuses [data-node-id] cards and SVG edges in place across live status updates', () => {
    const state = {};
    const canvas = createCoordinationCanvas(makeGraph('running', 12_000), vi.fn(), {
      state,
      digest: (n) => n.summary || '',
    });

    const nodeBefore = canvas.querySelector<HTMLElement>('[data-node-id="assignment:a"]')!;
    const depEdgeBefore = canvas.querySelector<SVGPathElement>(
      'svg[data-columns="3"] path[data-edge-key="assignment:a->assignment:b:dependency"]',
    )!;
    expect(nodeBefore).not.toBeNull();
    expect(depEdgeBefore).not.toBeNull();
    expect(nodeBefore.dataset.status).toBe('running');
    expect(nodeBefore.querySelector('.coordination-node-state-pill')?.textContent)
      .toBe('projectCoordination.graph.status.running');
    expect(nodeBefore.querySelector('.coordination-node-elapsed')?.textContent).toBe('12s');
    expect(canvas.querySelector('[data-node-id="assignment:b"] .coordination-node-deps')?.textContent)
      .toBe('↳ 1');

    // Update live status in place — DOM identity must be preserved!
    canvas.update(makeGraph('completed', 95_000));

    const nodeAfter = canvas.querySelector<HTMLElement>('[data-node-id="assignment:a"]')!;
    const depEdgeAfter = canvas.querySelector<SVGPathElement>(
      'svg[data-columns="3"] path[data-edge-key="assignment:a->assignment:b:dependency"]',
    )!;
    expect(nodeAfter).toBe(nodeBefore);
    expect(depEdgeAfter).toBe(depEdgeBefore);
    expect(nodeAfter.dataset.status).toBe('completed');
    expect(nodeAfter.querySelector('.coordination-node-state-pill')?.textContent)
      .toBe('projectCoordination.graph.status.completed');
    expect(nodeAfter.querySelector('.coordination-node-elapsed')?.textContent).toBe('1m 35s');
  });

  it('highlights connected edges and neighbors when clicking a node', () => {
    const canvas = createCoordinationCanvas(makeGraph('running'), vi.fn(), {
      state: {},
      digest: (n) => n.summary || '',
    });

    const btn = canvas.querySelector<HTMLButtonElement>('[data-node-id="assignment:b"] button')!;
    btn.click();

    const depEdge = canvas.querySelector<SVGPathElement>(
      'svg[data-columns="3"] path[data-edge-key="assignment:a->assignment:b:dependency"]',
    )!;
    const unrelatedEdge = canvas.querySelector<SVGPathElement>(
      'svg[data-columns="3"] path[data-edge-key="coordinator:c->assignment:a:dispatch"]',
    )!;
    expect(depEdge.getAttribute('data-edge-active')).toBe('true');
    expect(unrelatedEdge.getAttribute('data-edge-dim')).toBe('true');
    expect(canvas.querySelector<HTMLElement>('[data-node-id="assignment:a"]')?.dataset.connected)
      .toBe('true');
  });
});
