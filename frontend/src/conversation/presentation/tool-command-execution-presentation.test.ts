import { describe, expect, it } from 'vitest';
import { createToolCommandExecutionPresentation } from './tool-command-execution-presentation';

const messages: Record<string, string> = {
  'toolCommandExecution.commandUnavailable': 'No command was recorded for this tool call.',
  'toolCommandExecution.failed': 'failed',
  'toolCommandExecution.notRun': 'not run',
  'toolCommandExecution.timeout': 'timeout',
  'toolCmd.foldOutput': 'Show output',
  'toolCmd.foldCommand': 'Show command',
  'toolCmd.foldedCommand': 'Command',
  'toolCmd.foldedOutput': 'Output',
  'toolCard.command': 'Command',
};

const translate = (key: string, params?: Readonly<Record<string, string | number>>): string => {
  const template = messages[key] ?? key;
  if (!params) return template;
  return template.replace(/\{([A-Za-z0-9_]+)\}/g, (_, name: string) => String(params[name] ?? ''));
};

const presentation = createToolCommandExecutionPresentation({
  translate: translate as never,
});
const header = {
  iconHtml: '<svg></svg>',
  rootPillHtml: '',
  timerHtml: '',
  interruptHtml: '',
  rightControlsHtml: '',
};
const interaction = { bodyExpanded: false, outputExpanded: false };

function expectNoBarePrompt(html: string): void {
  expect(html).not.toContain('<code>$ </code>');
  expect(html).not.toContain('$ \n');
  expect(html).not.toMatch(/<code>\$\s*<\/code>/);
}

describe('tool command evidence across native and ACP histories/live rounds', () => {
  it('keeps the recorded native realtime command', () => {
    const html = presentation.renderRunningCommandHtml({
      toolName: 'run_command',
      toolCallId: 'call-native-live',
      status: 'searching',
      query: '$ echo native',
      toolArgs: '{"command":"echo native"}',
    }, header, interaction);
    expect(html).toContain('$ echo native');
    expect(html).not.toContain(messages['toolCommandExecution.commandUnavailable']);
  });

  it('keeps the recorded native history command', () => {
    const html = presentation.renderSettledCommandHtml({
      toolName: 'run_command',
      toolCallId: 'call-native-history',
      status: 'done',
      query: '$ echo native',
      toolArgs: { command: 'echo native' },
      toolContent: 'native\n[exit code: 0]',
    }, { exitCode: 0, output: 'native' }, header, interaction);
    expect(html).toContain('$ echo native');
    expect(html).not.toContain(messages['toolCommandExecution.commandUnavailable']);
  });

  it.each(['searching', 'done'])(
    'shows explicit missing command details instead of a bare $ prompt for %s rounds',
    status => {
      const round = {
        toolName: 'run_command',
        toolCallId: `call-missing-${status}`,
        status,
        query: '$',
        toolContent: status === 'done' ? 'output without command\n[exit code: 0]' : '',
      };
      const html = status === 'searching'
        ? presentation.renderRunningCommandHtml(round, header, interaction)
        : presentation.renderSettledCommandHtml(round, { exitCode: 0 }, header, interaction);
      expect(html).toContain(messages['toolCommandExecution.commandUnavailable']);
      expectNoBarePrompt(html);
    },
  );

  it('treats an empty recorded query as missing rather than fabricating a command', () => {
    const html = presentation.renderSettledCommandHtml({
      toolName: 'run_command',
      toolCallId: 'call-empty',
      status: 'done',
      query: '',
      toolContent: '',
    }, {}, header, interaction);
    expect(html).toContain(messages['toolCommandExecution.commandUnavailable']);
    expectNoBarePrompt(html);
  });

  it('rejects serialized ARGUMENT previews recorded by the ACP bridge', () => {
    for (const status of ['searching', 'done']) {
      const round = {
        toolName: 'run_command',
        toolCallId: `tofu-mcp-${status}`,
        origin: 'tofu_tool',
        status,
        query: '{"command":"ls -la"}',
        toolContent: status === 'done' ? 'file.txt\n[exit code: 0]' : '',
      };
      const html = status === 'searching'
        ? presentation.renderRunningCommandHtml(round, header, interaction)
        : presentation.renderSettledCommandHtml(round, { exitCode: 0 }, header, interaction);
      expect(html).toContain(messages['toolCommandExecution.commandUnavailable']);
      expect(html).not.toContain('ls -la');
      expectNoBarePrompt(html);
    }
  });

  it('keeps a recoverable historical query command without duplicating the prompt', () => {
    const html = presentation.renderSettledCommandHtml({
      toolName: 'run_command',
      toolCallId: 'call-query-history',
      status: 'done',
      query: '$ cargo test',
      toolContent: 'ok\n[exit code: 0]',
    }, { exitCode: 0 }, header, interaction);
    expect(html).toContain('$ cargo test');
    expect(html).not.toContain('$ $ cargo test');
  });

  it('keeps code_exec history commands and missing-code hints', () => {
    const present = presentation.renderSettledCommandHtml({
      toolName: 'code_exec',
      toolCallId: 'call-code',
      status: 'done',
      query: '$ print(1)',
      toolArgs: { command: 'print(1)' },
      toolContent: '1\n[exit code: 0]',
    }, { exitCode: 0 }, header, interaction);
    expect(present).toContain('$ print(1)');

    const missing = presentation.renderRunningCommandHtml({
      toolName: 'code_exec',
      toolCallId: 'call-code-missing',
      status: 'searching',
      query: '',
    }, header, interaction);
    expect(missing).toContain(messages['toolCommandExecution.commandUnavailable']);
    expectNoBarePrompt(missing);
  });
});
