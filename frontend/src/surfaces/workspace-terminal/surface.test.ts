// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { AnsiTerminalBuffer, stripAnsi } from './ansi';
import { mountWorkspaceTerminal, type TerminalSocketLike } from './index';

class FakeSocket implements TerminalSocketLike {
  readyState = 1;
  sent: string[] = [];
  closed = false;
  onopen: ((ev: Event) => void) | null = null;
  onmessage: ((ev: MessageEvent) => void) | null = null;
  onerror: ((ev: Event) => void) | null = null;
  onclose: ((ev: CloseEvent) => void) | null = null;

  send(data: string): void {
    this.sent.push(data);
  }
  close(): void {
    this.closed = true;
    this.readyState = 3;
  }
  emit(frame: Record<string, unknown>): void {
    this.onmessage?.(new MessageEvent('message', { data: JSON.stringify(frame) }));
  }
}

describe('workspace-terminal surface', () => {
  afterEach(() => {
    document.body.innerHTML = '';
    localStorage.clear();
  });

  it('parses ANSI SGR styles, carriage returns, and bounded scrollback safely', () => {
    const buf = new AnsiTerminalBuffer(50);
    buf.write('\x1b[32mPASS\x1b[0m tests/app.test.ts\r\n\x1b[1;31mFAIL\x1b[0m line 2\n');
    const lines = buf.getLines();
    expect(lines[0].spans[0].style.fg).toBe('green');
    expect(lines[0].plainText).toBe('PASS tests/app.test.ts');
    expect(lines[1].spans[0].style.fg).toBe('red');
    expect(lines[1].spans[0].style.bold).toBe(true);
    expect(stripAnsi('\x1b[32mok\x1b[0m')).toBe('ok');
  });

  it('streams interactive terminal sessions, executes commands, sends SIGINT, and attaches output to composer', () => {
    const host = document.createElement('div');
    document.body.appendChild(host);
    const sockets: FakeSocket[] = [];
    const attached: string[] = [];

    const ctrl = mountWorkspaceTerminal(host, {
      document,
      lang: () => 'en',
      getConvId: () => 'conv-term',
      createSocket: () => {
        const s = new FakeSocket();
        sockets.push(s);
        return s;
      },
      fetchScripts: vi.fn(async () => [
        { id: 'npm:test', name: 'npm run test', command: 'npm run test', source: 'package.json', category: 'test' as const },
      ]),
      onAttachOutput: (text) => { attached.push(text); },
    });

    ctrl.open({ runCommand: 'cargo test', title: 'Tests' });
    expect(ctrl.isOpen()).toBe(true);
    expect(sockets).toHaveLength(1);

    sockets[0].emit({ type: 'ready', cwd: '/repo', shell: '/bin/bash', pty: true });
    expect(JSON.parse(sockets[0].sent[0])).toEqual({ type: 'input', data: 'cargo test\n' });

    sockets[0].emit({ type: 'output', data: '\x1b[31merror[E0308]: mismatched types\x1b[0m\n' });
    expect(host.querySelector('.wt-fg-red')?.textContent).toContain('mismatched types');

    // Interrupt sends SIGINT
    host.querySelector<HTMLButtonElement>('[data-wt-action="interrupt"]')!.click();
    expect(JSON.parse(sockets[0].sent[1])).toEqual({ type: 'signal', signal: 'SIGINT' });

    // Attach output compiles terminal evidence into composer
    host.querySelector<HTMLButtonElement>('[data-wt-action="attach-output"]')!.click();
    expect(attached).toHaveLength(1);
    expect(attached[0]).toContain('mismatched types');

    ctrl.dispose();
    expect(sockets[0].closed).toBe(true);
  });

  it('recovers cleanly when WebSocket creation throws, ignores non-object frames, and drops stale script responses', async () => {
    const host = document.createElement('div');
    document.body.appendChild(host);
    let currentConv = 'conv-a';
    const pending: {
      resolve?: (scripts: { id: string; name: string; command: string; source: string; category: 'test' }[]) => void;
    } = {};
    const sockets: FakeSocket[] = [];
    let shouldThrow = true;

    const ctrl = mountWorkspaceTerminal(host, {
      document,
      lang: () => 'en',
      getConvId: () => currentConv,
      createSocket: () => {
        if (shouldThrow) throw new Error('SecurityError');
        const s = new FakeSocket();
        sockets.push(s);
        return s;
      },
      fetchScripts: () => new Promise((resolve) => { pending.resolve = resolve; }),
    });

    ctrl.open();
    expect(host.textContent).toContain('failed to open WebSocket');

    // Switch conversation before stale scripts resolve.
    currentConv = 'conv-b';
    pending.resolve?.([{ id: 's1', name: 'Stale Script', command: 'echo stale', source: 'package.json', category: 'test' }]);
    await Promise.resolve();
    await Promise.resolve();
    expect(host.textContent).not.toContain('Stale Script');

    // Non-object JSON frames do not throw.
    shouldThrow = false;
    ctrl.open({ runCommand: 'echo ok' });
    expect(() => {
      sockets[0].onmessage?.(new MessageEvent('message', { data: 'null' }));
      sockets[0].onmessage?.(new MessageEvent('message', { data: '[1,2,3]' }));
      sockets[0].onmessage?.(new MessageEvent('message', { data: '"raw"' }));
    }).not.toThrow();

    ctrl.dispose();
  });
});
