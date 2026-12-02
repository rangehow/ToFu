// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import {
  buildToolSections,
  classifyDisabledRule,
  createConversationToolsController,
  isToolDisabledByRules,
} from './controller';
import type { Translator } from '../../i18n';
import type { ToolInventorySnapshot } from '../settings/tools-inventory';

const SAMPLE_INVENTORY: ToolInventorySnapshot = {
  totals: { tools: 4 },
  groups: [
    {
      id: 'project',
      families: [
        {
          key: 'project',
          description: 'Project file operations',
          tools: [
            { name: 'read_files', description: 'Read files' },
            { name: 'edit_file', description: 'Edit files', write: true },
          ],
        },
      ],
    },
    {
      id: 'mcp',
      families: [
        {
          key: 'mcp',
          mcp_tools: [
            { name: 'mcp__github__create_issue', server: 'github', write: true },
            { name: 'mcp__github__list_prs', server: 'github', write: false },
          ],
        },
      ],
    },
  ],
};

describe('conversation-tools controller', () => {
  it('classifies and evaluates exact, MCP server wildcard, and namespace rules', () => {
    expect(classifyDisabledRule('mcp__github__*')).toEqual({
      kind: 'mcp_server',
      display: 'github',
    });
    expect(classifyDisabledRule('namespace:browser')).toEqual({
      kind: 'namespace',
      display: 'browser',
    });
    expect(classifyDisabledRule('edit_file')).toEqual({
      kind: 'tool',
      display: 'edit_file',
    });

    const rules = ['edit_file', 'mcp__github__*', 'namespace:browser'];
    expect(isToolDisabledByRules('edit_file', 'project', rules)).toEqual({
      disabled: true,
      direct: true,
      matchedRule: 'edit_file',
    });
    expect(isToolDisabledByRules('mcp__github__create_issue', 'github', rules)).toEqual({
      disabled: true,
      direct: false,
      matchedRule: 'mcp__github__*',
    });
    expect(isToolDisabledByRules('browser_click', 'browser', rules)).toEqual({
      disabled: true,
      direct: false,
      matchedRule: 'namespace:browser',
    });
    // Gateway meta-tools can never be disabled.
    expect(isToolDisabledByRules('search_tools', 'gateway', ['search_tools'])).toEqual({
      disabled: false,
      direct: false,
      matchedRule: '',
    });
  });

  it('groups MCP servers separately from first-party families', () => {
    const sections = buildToolSections(SAMPLE_INVENTORY);
    expect(sections.map((s) => s.rule)).toEqual(['mcp__github__*', 'namespace:project']);
    expect(sections[0].tools.map((t) => t.name)).toEqual([
      'mcp__github__create_issue',
      'mcp__github__list_prs',
    ]);
  });

  it('renders observed, disabled, and catalog sections and wires disable/restore', async () => {
    const disabled = new Set<string>(['edit_file']);
    const setToolDisabled = vi.fn((rule: string, disable: boolean) => {
      if (disable) disabled.add(rule);
      else disabled.delete(rule);
      return true;
    });
    const restoreAll = vi.fn(() => {
      disabled.clear();
      return true;
    });
    const ctrl = createConversationToolsController({
      document,
      translate: ((key: string) => String(key)) as Translator,
      fetchInventory: vi.fn(async () => SAMPLE_INVENTORY),
      getDisabledTools: () => Array.from(disabled),
      setToolDisabled,
      restoreAll,
      getObservedTools: () => [
        { name: 'mcp__github__create_issue', source: 'discovered', namespace: 'github' },
      ],
    });

    await ctrl.open();
    expect(ctrl.isOpen()).toBe(true);
    const panel = document.getElementById('convToolsPopover')!;
    expect(panel).not.toBeNull();
    expect(panel.textContent).toContain('edit_file');
    expect(panel.textContent).toContain('mcp__github__create_issue');
    expect(panel.textContent).toContain('MCP · github');

    // Click disable on observed MCP tool
    const disableBtn = panel.querySelector<HTMLButtonElement>(
      'button[data-ct-rule="mcp__github__create_issue"][data-ct-disable="true"]',
    );
    expect(disableBtn).not.toBeNull();
    disableBtn!.click();
    expect(setToolDisabled).toHaveBeenCalledWith('mcp__github__create_issue', true);

    // Click restore all
    const restoreAllBtn = panel.querySelector<HTMLButtonElement>('[data-ct-restore-all]');
    expect(restoreAllBtn?.hidden).toBe(false);
    restoreAllBtn!.click();
    expect(restoreAll).toHaveBeenCalled();
    expect(disabled.size).toBe(0);

    ctrl.destroy();
    expect(document.getElementById('convToolsPopover')).toBeNull();
  });
});
