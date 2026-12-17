/**
 * Conversation-scoped tool addition & deletion popover controller.
 *
 * Responsibility: present an anchored, searchable drawer over the composer for
 * viewing active/discovered tools, disabling/re-enabling individual tools,
 * families (`namespace:<ns>`), or MCP servers (`mcp__<server>__*`) in the
 * current conversation without breaking the KV prompt-cache prefix.
 * Entry point: `createConversationToolsController`.
 */

import { escapeHtmlText } from '../../html-safety';
import type { Translator } from '../../i18n';
import { createLifecycleScope, type LifecycleScope } from '../../lifecycle';
import type { ToolInventoryItem, ToolInventorySnapshot } from '../settings/tools-inventory';

export type ToolProfile = 'full' | 'coding' | 'minimal';
export type SelectableToolProfile = 'full' | 'coding';

export interface ObservedConversationTool {
  readonly name: string;
  readonly source: 'called' | 'discovered';
  readonly namespace?: string;
}

export interface ConversationToolsPorts {
  readonly document: Document;
  readonly translate: Translator;
  readonly fetchInventory: (signal?: AbortSignal) => Promise<ToolInventorySnapshot | null>;
  readonly getDisabledTools: () => readonly string[];
  readonly setToolDisabled: (rule: string, disable: boolean) => boolean;
  readonly restoreAll: () => boolean;
  readonly getObservedTools: () => readonly ObservedConversationTool[];
  readonly onDisabledToolsChanged?: (listener: (rules: readonly string[]) => void) => () => void;
  readonly getToolProfile?: () => ToolProfile;
  readonly setToolProfile?: (profile: SelectableToolProfile) => boolean;
  readonly onToolProfileChanged?: (listener: (profile: ToolProfile) => void) => () => void;
}

export interface ConversationToolsController {
  toggle(event?: Event | null, initialFilter?: string): Promise<void>;
  open(initialFilter?: string): Promise<void>;
  close(): void;
  isOpen(): boolean;
  destroy(): void;
}

interface GroupedToolSection {
  readonly id: string;
  readonly title: string;
  readonly rule: string;
  readonly kind: 'mcp' | 'family';
  readonly description: string;
  readonly tools: readonly ToolInventoryItem[];
}

const PROTECTED_GATEWAYS = new Set([
  'search_tools', 'execute', 'execute_tools', 'execute_program',
]);

export function classifyDisabledRule(rule: string): {
  readonly kind: 'mcp_server' | 'namespace' | 'tool';
  readonly display: string;
} {
  if (rule.startsWith('mcp__') && rule.endsWith('__*')) {
    return { kind: 'mcp_server', display: rule.slice(5, -3) };
  }
  if (rule.startsWith('namespace:')) {
    return { kind: 'namespace', display: rule.slice('namespace:'.length) };
  }
  return { kind: 'tool', display: rule };
}

export function isToolDisabledByRules(
  name: string,
  namespace: string,
  rules: readonly string[],
): { readonly disabled: boolean; readonly direct: boolean; readonly matchedRule: string } {
  const clean = name.trim();
  if (!clean || PROTECTED_GATEWAYS.has(clean)) {
    return { disabled: false, direct: false, matchedRule: '' };
  }
  if (rules.includes(clean)) {
    return { disabled: true, direct: true, matchedRule: clean };
  }
  if (clean.startsWith('mcp__')) {
    const parts = clean.split('__');
    if (parts.length >= 3) {
      const serverWildcard = `mcp__${parts[1]}__*`;
      if (rules.includes(serverWildcard)) {
        return { disabled: true, direct: false, matchedRule: serverWildcard };
      }
      const serverNs = `namespace:${parts[1].toLowerCase()}`;
      if (rules.includes(serverNs)) {
        return { disabled: true, direct: false, matchedRule: serverNs };
      }
    }
    if (rules.includes('namespace:mcp')) {
      return { disabled: true, direct: false, matchedRule: 'namespace:mcp' };
    }
  }
  const nsRule = namespace ? `namespace:${namespace.trim().toLowerCase()}` : '';
  if (nsRule && rules.includes(nsRule)) {
    return { disabled: true, direct: false, matchedRule: nsRule };
  }
  return { disabled: false, direct: false, matchedRule: '' };
}

export function buildToolSections(snapshot: ToolInventorySnapshot | null): readonly GroupedToolSection[] {
  if (!snapshot?.groups) return [];
  const familySections: GroupedToolSection[] = [];
  const mcpByServer = new Map<string, ToolInventoryItem[]>();

  for (const group of snapshot.groups) {
    for (const family of group.families || []) {
      const builtinTools = (family.tools || []).filter(
        (tool) => tool?.name && !PROTECTED_GATEWAYS.has(tool.name),
      );
      if (builtinTools.length) {
        familySections.push({
          id: `family:${family.key}`,
          title: family.plugin_name ? `${family.key} (${family.plugin_name})` : family.key,
          rule: `namespace:${family.key.toLowerCase()}`,
          kind: 'family',
          description: family.description || '',
          tools: builtinTools,
        });
      }
      for (const mcpTool of family.mcp_tools || []) {
        if (!mcpTool?.name) continue;
        const server = mcpTool.server || (
          mcpTool.name.startsWith('mcp__') ? mcpTool.name.split('__')[1] || 'mcp' : 'mcp'
        );
        const list = mcpByServer.get(server) ?? [];
        list.push(mcpTool);
        mcpByServer.set(server, list);
      }
    }
  }

  const mcpSections: GroupedToolSection[] = Array.from(mcpByServer.entries())
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([server, tools]) => ({
      id: `mcp:${server}`,
      title: `MCP · ${server}`,
      rule: `mcp__${server}__*`,
      kind: 'mcp',
      description: '',
      tools: tools.sort((a, b) => a.name.localeCompare(b.name)),
    }));

  return [...mcpSections, ...familySections];
}

export function createConversationToolsController(
  ports: ConversationToolsPorts,
): ConversationToolsController {
  let openState: {
    panel: HTMLElement;
    scope: LifecycleScope;
    abort: AbortController;
  } | null = null;
  let cachedInventory: ToolInventorySnapshot | null = null;
  let inventoryLoading = false;
  let inventoryError = '';
  let query = '';
  const expandedSections = new Set<string>();
  let destroyed = false;

  const t = ports.translate;

  function positionPanel(panel: HTMLElement): void {
    const trigger = ports.document.getElementById('convToolsTrigger');
    if (!trigger) return;
    const rect = trigger.getBoundingClientRect();
    const viewW = ports.document.defaultView?.innerWidth ?? 1024;
    const panelW = Math.min(420, Math.max(300, viewW - 24));
    const left = Math.max(12, Math.min(rect.left, viewW - panelW - 12));
    const bottom = Math.max(12, (ports.document.defaultView?.innerHeight ?? 768) - rect.top + 8);
    panel.style.width = `${panelW}px`;
    panel.style.left = `${left}px`;
    panel.style.bottom = `${bottom}px`;
  }

  function renderProfile(panel: HTMLElement): void {
    const profile: ToolProfile = ports.getToolProfile ? ports.getToolProfile() : 'full';
    panel.querySelectorAll<HTMLButtonElement>('[data-ct-profile]').forEach((btn) => {
      const value = btn.dataset.ctProfile;
      const active = value === profile;
      btn.classList.toggle('is-active', active);
      btn.setAttribute('aria-pressed', active ? 'true' : 'false');
    });
    const note = panel.querySelector<HTMLElement>('[data-ct-profile-note]');
    if (note) {
      note.hidden = profile === 'full';
    }
  }

  function renderBody(panel: HTMLElement): void {
    const body = panel.querySelector<HTMLElement>('[data-ct-body]');
    const restoreBtn = panel.querySelector<HTMLButtonElement>('[data-ct-restore-all]');
    const footer = panel.querySelector<HTMLElement>('[data-ct-footer]');
    if (!body) return;

    const rules = ports.getDisabledTools();
    if (restoreBtn) {
      restoreBtn.hidden = rules.length === 0;
    }

    const q = query.trim().toLowerCase();
    const chunks: string[] = [];

    // 1. Disabled in this conversation (always surfaced first when present).
    const visibleRules = q
      ? rules.filter((rule) => rule.toLowerCase().includes(q))
      : rules;
    if (visibleRules.length) {
      const ruleRows = visibleRules.map((rule) => {
        const info = classifyDisabledRule(rule);
        const scopeLabel = info.kind === 'mcp_server'
          ? t('convTools.scopeMcpServer')
          : info.kind === 'namespace'
            ? t('convTools.scopeFamily')
            : t('convTools.scopeTool');
        return `<div class="ct-row ct-row--disabled">
          <div class="ct-row-main">
            <code class="ct-name">${escapeHtmlText(info.display)}</code>
            <span class="ct-tag ct-tag--scope">${escapeHtmlText(scopeLabel)}</span>
          </div>
          <button type="button" class="ct-action-btn ct-action-btn--restore" data-ct-rule="${escapeHtmlText(rule)}" data-ct-disable="false">${escapeHtmlText(t('convTools.restore'))}</button>
        </div>`;
      }).join('');
      chunks.push(`<section class="ct-section">
        <div class="ct-section-head"><span>${escapeHtmlText(t('convTools.disabledSection'))}</span><span class="ct-count">${visibleRules.length}</span></div>
        <div class="ct-list">${ruleRows}</div>
      </section>`);
    }

    // 2. Observed (called or discovered via search_tools) in this conversation.
    const observed = ports.getObservedTools().filter((item) => (
      !q || item.name.toLowerCase().includes(q)
        || (item.namespace || '').toLowerCase().includes(q)
    ));
    if (observed.length) {
      const obsRows = observed.map((item) => {
        const status = isToolDisabledByRules(item.name, item.namespace || '', rules);
        const sourceTag = item.source === 'called'
          ? t('convTools.tagCalled')
          : t('convTools.tagDiscovered');
        const toggleRule = status.disabled && !status.direct ? status.matchedRule : item.name;
        const btnLabel = status.disabled
          ? (status.direct ? t('convTools.restore') : t('convTools.disabledByGroup'))
          : t('convTools.disable');
        return `<div class="ct-row${status.disabled ? ' is-off' : ''}">
          <div class="ct-row-main">
            <code class="ct-name">${escapeHtmlText(item.name)}</code>
            <span class="ct-tag">${escapeHtmlText(sourceTag)}</span>
          </div>
          <button type="button" class="ct-action-btn${status.disabled ? ' ct-action-btn--restore' : ' ct-action-btn--disable'}" data-ct-rule="${escapeHtmlText(toggleRule)}" data-ct-disable="${status.disabled ? 'false' : 'true'}">${escapeHtmlText(btnLabel)}</button>
        </div>`;
      }).join('');
      chunks.push(`<section class="ct-section">
        <div class="ct-section-head"><span>${escapeHtmlText(t('convTools.observedSection'))}</span><span class="ct-count">${observed.length}</span></div>
        <div class="ct-list">${obsRows}</div>
      </section>`);
    }

    // 3. All tool families & connected MCP servers.
    if (inventoryLoading && !cachedInventory) {
      chunks.push(`<div class="ct-status">${escapeHtmlText(t('convTools.loading'))}</div>`);
    } else if (inventoryError && !cachedInventory) {
      chunks.push(`<div class="ct-status ct-status--err">${escapeHtmlText(inventoryError)}</div>`);
    } else {
      const sections = buildToolSections(cachedInventory);
      const renderedGroups: string[] = [];
      for (const sec of sections) {
        const secMatches = !q
          || sec.title.toLowerCase().includes(q)
          || sec.rule.toLowerCase().includes(q)
          || sec.description.toLowerCase().includes(q)
          || (q === 'mcp' && sec.kind === 'mcp');
        const matchingTools = secMatches
          ? sec.tools
          : sec.tools.filter((tool) => (
            tool.name.toLowerCase().includes(q)
            || (tool.description || '').toLowerCase().includes(q)
          ));
        if (!matchingTools.length) continue;

        const groupDisabled = rules.includes(sec.rule);
        const isOpen = expandedSections.has(sec.id) || (q.length > 0 && matchingTools.length <= 12);
        const toolRowsHtml = isOpen
          ? `<div class="ct-group-tools">${matchingTools.map((tool) => {
            const st = isToolDisabledByRules(tool.name, sec.kind === 'family' ? sec.rule.slice('namespace:'.length) : '', rules);
            const targetRule = st.disabled && !st.direct ? st.matchedRule : tool.name;
            const label = st.disabled
              ? (st.direct ? t('convTools.restore') : t('convTools.disabledByGroup'))
              : t('convTools.disable');
            return `<div class="ct-row ct-row--nested${st.disabled ? ' is-off' : ''}">
              <div class="ct-row-main">
                <code class="ct-name">${escapeHtmlText(tool.name)}</code>
                ${tool.write ? `<span class="ct-tag ct-tag--write">${escapeHtmlText(t('toolsInv.writeBadge'))}</span>` : ''}
              </div>
              <button type="button" class="ct-action-btn${st.disabled ? ' ct-action-btn--restore' : ' ct-action-btn--disable'}" data-ct-rule="${escapeHtmlText(targetRule)}" data-ct-disable="${st.disabled ? 'false' : 'true'}">${escapeHtmlText(label)}</button>
            </div>`;
          }).join('')}</div>`
          : '';

        renderedGroups.push(`<div class="ct-group${groupDisabled ? ' is-off' : ''}">
          <div class="ct-group-head">
            <button type="button" class="ct-group-expand" data-ct-expand="${escapeHtmlText(sec.id)}" aria-expanded="${isOpen ? 'true' : 'false'}">
              <svg class="ct-chevron${isOpen ? ' is-open' : ''}" width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polyline points="9 18 15 12 9 6"/></svg>
              <span class="ct-group-title">${escapeHtmlText(sec.title)}</span>
              <span class="ct-count">${matchingTools.length}</span>
            </button>
            <button type="button" class="ct-action-btn${groupDisabled ? ' ct-action-btn--restore' : ' ct-action-btn--disable'}" data-ct-rule="${escapeHtmlText(sec.rule)}" data-ct-disable="${groupDisabled ? 'false' : 'true'}">${escapeHtmlText(groupDisabled ? t('convTools.restore') : t('convTools.disableGroup'))}</button>
          </div>
          ${toolRowsHtml}
        </div>`);
      }

      if (renderedGroups.length) {
        chunks.push(`<section class="ct-section">
          <div class="ct-section-head"><span>${escapeHtmlText(t('convTools.catalogSection'))}</span></div>
          <div class="ct-groups">${renderedGroups.join('')}</div>
        </section>`);
      } else if (!chunks.length) {
        chunks.push(`<div class="ct-status">${escapeHtmlText(t('convTools.emptySearch'))}</div>`);
      }
    }

    body.innerHTML = chunks.join('');
    if (footer) {
      footer.textContent = rules.length
        ? t('convTools.footerDisabled', { n: rules.length })
        : t('convTools.footerAllEnabled');
    }
  }

  function close(): void {
    const active = openState;
    if (!active) return;
    openState = null;
    active.abort.abort();
    active.scope.destroy();
    active.panel.remove();
    const trigger = ports.document.getElementById('convToolsTrigger');
    trigger?.setAttribute('aria-expanded', 'false');
    trigger?.classList.remove('open');
  }

  async function open(initialFilter = ''): Promise<void> {
    if (destroyed) return;
    if (openState) {
      if (initialFilter && initialFilter !== query) {
        query = initialFilter;
        const input = openState.panel.querySelector<HTMLInputElement>('[data-ct-search]');
        if (input) input.value = query;
        renderBody(openState.panel);
      }
      return;
    }

    query = initialFilter || '';
    const scope = createLifecycleScope();
    const abort = new AbortController();
    const panel = ports.document.createElement('div');
    panel.id = 'convToolsPopover';
    panel.className = 'conv-tools-popover';
    panel.setAttribute('role', 'dialog');
    panel.setAttribute('aria-label', t('convTools.title'));
    panel.innerHTML = `
      <div class="ct-header">
        <div class="ct-header-top">
          <div class="ct-header-text">
            <div class="ct-title-row">
              <span class="ct-title">${escapeHtmlText(t('convTools.title'))}</span>
              <span class="ct-prefix-pill" title="${escapeHtmlText(t('convTools.prefixHint'))}">${escapeHtmlText(t('convTools.prefixBadge'))}</span>
            </div>
            <div class="ct-subtitle">${escapeHtmlText(t('convTools.subtitle'))}</div>
          </div>
          <button type="button" class="ct-restore-all-btn" data-ct-restore-all hidden>${escapeHtmlText(t('convTools.restoreAll'))}</button>
        </div>
        <div class="ct-profile-row">
          <span class="ct-profile-label" id="convToolsProfileLabel">${escapeHtmlText(t('convTools.profileLabel'))}</span>
          <div class="ct-profile-segment" role="group" aria-labelledby="convToolsProfileLabel" data-ct-profile-group>
            <button type="button" class="ct-profile-btn" data-ct-profile="full" aria-pressed="true">${escapeHtmlText(t('convTools.profileFull'))}</button>
            <button type="button" class="ct-profile-btn" data-ct-profile="coding" aria-pressed="false">${escapeHtmlText(t('convTools.profileCoding'))}</button>
          </div>
          <span class="ct-prefix-pill ct-profile-hint-pill" title="${escapeHtmlText(t('convTools.profileHint'))}">${escapeHtmlText(t('convTools.profileNextTurn'))}</span>
        </div>
        <div class="ct-subtitle ct-profile-note" data-ct-profile-note hidden>${escapeHtmlText(t('convTools.profileHint'))}</div>
      </div>
      <div class="ct-search-wrap">
        <input type="search" class="ct-search-input" data-ct-search placeholder="${escapeHtmlText(t('convTools.searchPlaceholder'))}" value="${escapeHtmlText(query)}" autocomplete="off" spellcheck="false" />
      </div>
      <div class="ct-body" data-ct-body></div>
      <div class="ct-footer" data-ct-footer></div>
    `;

    ports.document.body.appendChild(panel);
    positionPanel(panel);

    const trigger = ports.document.getElementById('convToolsTrigger');
    trigger?.setAttribute('aria-expanded', 'true');
    trigger?.classList.add('open');

    openState = { panel, scope, abort };

    scope.listen(panel, 'click', (raw) => {
      const target = raw.target instanceof Element ? raw.target : null;
      if (!target) return;
      const profileBtn = target.closest<HTMLButtonElement>('[data-ct-profile]');
      if (profileBtn) {
        raw.preventDefault();
        const next = profileBtn.dataset.ctProfile;
        if (next === 'full' || next === 'coding') {
          ports.setToolProfile?.(next);
          renderProfile(panel);
        }
        return;
      }
      const restoreAllBtn = target.closest('[data-ct-restore-all]');
      if (restoreAllBtn) {
        raw.preventDefault();
        ports.restoreAll();
        renderBody(panel);
        return;
      }
      const expandBtn = target.closest<HTMLElement>('[data-ct-expand]');
      if (expandBtn) {
        raw.preventDefault();
        const id = expandBtn.dataset.ctExpand || '';
        if (expandedSections.has(id)) expandedSections.delete(id);
        else expandedSections.add(id);
        renderBody(panel);
        return;
      }
      const actionBtn = target.closest<HTMLElement>('[data-ct-rule]');
      if (actionBtn) {
        raw.preventDefault();
        const rule = actionBtn.dataset.ctRule || '';
        const disable = actionBtn.dataset.ctDisable === 'true';
        if (rule) {
          ports.setToolDisabled(rule, disable);
          renderBody(panel);
        }
      }
    });

    const searchInput = panel.querySelector<HTMLInputElement>('[data-ct-search]');
    if (searchInput) {
      scope.listen(searchInput, 'input', () => {
        query = searchInput.value;
        renderBody(panel);
      });
    }

    scope.listen(ports.document, 'keydown', (raw) => {
      const e = raw as KeyboardEvent;
      if (e.key === 'Escape') {
        e.preventDefault();
        e.stopImmediatePropagation();
        close();
      }
    }, { capture: true });

    scope.listen(ports.document, 'mousedown', (raw) => {
      const target = raw.target instanceof Node ? raw.target : null;
      if (!target) return;
      if (panel.contains(target)) return;
      if (trigger && trigger.contains(target)) return;
      close();
    });

    if (ports.document.defaultView) {
      scope.listen(ports.document.defaultView, 'resize', () => positionPanel(panel));
    }
    if (ports.onDisabledToolsChanged) {
      const unsub = ports.onDisabledToolsChanged(() => {
        if (openState?.panel === panel) renderBody(panel);
      });
      scope.add(unsub);
    }
    if (ports.onToolProfileChanged) {
      const unsub = ports.onToolProfileChanged(() => {
        if (openState?.panel === panel) renderProfile(panel);
      });
      scope.add(unsub);
    }

    renderProfile(panel);
    renderBody(panel);
    searchInput?.focus({ preventScroll: true });

    if (!cachedInventory && !inventoryLoading) {
      inventoryLoading = true;
      inventoryError = '';
      renderBody(panel);
      try {
        const snapshot = await ports.fetchInventory(abort.signal);
        if (!abort.signal.aborted && openState?.panel === panel) {
          cachedInventory = snapshot;
          inventoryError = snapshot ? '' : t('convTools.loadFailed');
        }
      } catch (err) {
        if (!abort.signal.aborted && openState?.panel === panel) {
          inventoryError = err instanceof Error ? err.message : t('convTools.loadFailed');
        }
      } finally {
        inventoryLoading = false;
        if (!abort.signal.aborted && openState?.panel === panel) {
          renderBody(panel);
        }
      }
    }
  }

  async function toggle(event?: Event | null, initialFilter = ''): Promise<void> {
    if (event && typeof event.stopPropagation === 'function') {
      event.stopPropagation();
    }
    if (openState && !initialFilter) {
      close();
      return;
    }
    await open(initialFilter);
  }

  return {
    toggle,
    open,
    close,
    isOpen: () => openState !== null,
    destroy: () => {
      destroyed = true;
      close();
    },
  };
}
