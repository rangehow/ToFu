/**
 * Pure declarative lit-html view for the Conversation Context & Execution Dock.
 *
 * Responsibility: render the calm editorial right-hand cockpit across simple
 * and complex conversations with zero DOM side effects and 100% localized copy.
 */
import { html, nothing, type TemplateResult } from 'lit-html';
import { unsafeHTML } from 'lit-html/directives/unsafe-html.js';
import type {
  ConversationDockActions,
  ConversationDockModel,
  ConversationDockViewState,
  DockAgentEntry,
  DockAssetFilter,
  DockDeliverableItem,
  DockSectionId,
} from './types';

export type DockTranslate = (key: string, vars?: Record<string, string | number>) => string;

export interface ConversationDockViewProps {
  readonly model: ConversationDockModel;
  readonly state: ConversationDockViewState;
  readonly t: DockTranslate;
}

const TODO_PREVIEW_LIMIT = 5;
const TOOLS_PREVIEW_LIMIT = 6;
const CITATIONS_PREVIEW_LIMIT = 8;

function formatTokens(value: number | null): string {
  if (value === null || !Number.isFinite(value)) return '—';
  if (value >= 1_000_000) return `${(value / 1_000_000).toFixed(2)}M`;
  if (value >= 10_000) return `${(value / 1_000).toFixed(1)}k`;
  if (value >= 1_000) return `${(value / 1_000).toFixed(2)}k`;
  return String(Math.round(value));
}

function formatUsd(value: number | null): string {
  if (value === null || !Number.isFinite(value) || value <= 0) return '—';
  if (value >= 1) return `$${value.toFixed(2)}`;
  if (value >= 0.01) return `$${value.toFixed(3)}`;
  return `$${value.toFixed(4)}`;
}

function formatCny(value: number | null): string {
  if (value === null || !Number.isFinite(value) || value <= 0) return '—';
  if (value >= 1) return `¥${value.toFixed(2)}`;
  if (value >= 0.01) return `¥${value.toFixed(3)}`;
  return `¥${value.toFixed(4)}`;
}

function formatDurationMs(ms: number | null): string {
  if (ms === null || !Number.isFinite(ms) || ms <= 0) return '';
  if (ms < 1000) return `${Math.round(ms)}ms`;
  const sec = ms / 1000;
  if (sec < 60) return `${sec.toFixed(1)}s`;
  const min = Math.floor(sec / 60);
  const rem = Math.round(sec % 60);
  return `${min}m ${String(rem).padStart(2, '0')}s`;
}

function formatElapsedSeconds(seconds: number | null): string {
  if (seconds === null || !Number.isFinite(seconds) || seconds < 0) return '';
  const total = Math.round(seconds);
  if (total < 60) return `${total}s`;
  const m = Math.floor(total / 60);
  const s = total % 60;
  if (m < 60) return `${m}m ${String(s).padStart(2, '0')}s`;
  return `${Math.floor(m / 60)}h ${String(m % 60).padStart(2, '0')}m`;
}

function renderSectionHeader(
  id: DockSectionId,
  title: string,
  badge: string,
  collapsed: boolean,
  actions: ConversationDockActions,
  extra?: TemplateResult | typeof nothing,
): TemplateResult {
  return html`
    <div class="cd-card__head">
      <button
        type="button"
        class="cd-card__toggle"
        aria-expanded=${collapsed ? 'false' : 'true'}
        aria-controls=${`cd-sec-${id}`}
        @click=${() => actions.toggleSection(id)}
      >
        <span class="cd-card__chevron" aria-hidden="true">
          <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><polyline points="6 9 12 15 18 9"/></svg>
        </span>
        <span class="cd-card__title">${title}</span>
        ${badge ? html`<span class="cd-pill">${badge}</span>` : nothing}
      </button>
      ${extra ?? nothing}
    </div>
  `;
}

function renderTelemetrySection(
  model: ConversationDockModel,
  state: ConversationDockViewState,
  t: DockTranslate,
  actions: ConversationDockActions,
): TemplateResult {
  const { telemetry } = model;
  const collapsed = Boolean(state.collapsedSections.telemetry);
  const pctClamped = telemetry.contextPct !== null ? Math.max(0, Math.min(100, telemetry.contextPct)) : 0;
  const durationLabel = formatDurationMs(telemetry.latestDurationMs);
  const turnBadge = telemetry.turnCount > 0 ? t('convDock.turnsCount', { count: telemetry.turnCount }) : '';

  const contextReadout = telemetry.contextKnown && telemetry.contextLimit
    ? `${formatTokens(telemetry.contextUsed)} / ${formatTokens(telemetry.contextLimit)}`
    : telemetry.contextUsed > 0
      ? formatTokens(telemetry.contextUsed)
      : t('convDock.awaitingUsage');

  return html`
    <section class="cd-card" data-part="telemetry" data-collapsed=${collapsed ? 'true' : 'false'}>
      ${renderSectionHeader(
        'telemetry',
        t('convDock.sectionTelemetry'),
        turnBadge,
        collapsed,
        actions,
        durationLabel ? html`<span class="cd-head-meta">${durationLabel}</span>` : nothing,
      )}
      <div class="cd-card__body" id="cd-sec-telemetry" ?hidden=${collapsed}>
        <div class="cd-model-row">
          <span class="cd-model-brand" aria-hidden="true">
            ${telemetry.brandIconHtml
              ? unsafeHTML(telemetry.brandIconHtml)
              : html`<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M12 2v4M12 18v4M4.93 4.93l2.83 2.83M16.24 16.24l2.83 2.83M2 12h4M18 12h4M4.93 19.07l2.83-2.83M16.24 7.76l2.83-2.83"/></svg>`}
          </span>
          <div class="cd-model-meta">
            <div class="cd-model-line">
              <span class="cd-model-name" title=${telemetry.modelId || ''}>
                ${telemetry.modelLabel || t('convDock.modelDefault')}
              </span>
              ${telemetry.depth
                ? html`<span class="cd-depth-badge">${telemetry.depth}</span>`
                : nothing}
            </div>
            ${telemetry.providerLabel || telemetry.accountLabel || telemetry.modes.length > 0
              ? html`
                <div class="cd-model-sub">
                  ${telemetry.providerLabel
                    ? html`<span class="cd-provider-chip">${telemetry.providerLabel}</span>`
                    : nothing}
                  ${telemetry.accountLabel
                    ? html`<span class="cd-provider-chip cd-account-chip">${telemetry.accountLabel}</span>`
                    : nothing}
                  ${telemetry.modes.map((m) => html`<span class="cd-mode-chip">${m}</span>`)}
                </div>
              `
              : nothing}
          </div>
        </div>

        <div class="cd-meter" data-zone=${telemetry.contextZone}>
          <div class="cd-meter__row">
            <span class="cd-meter__label">${t('convDock.contextWindow')}</span>
            <span class="cd-meter__value">
              ${contextReadout}
              ${telemetry.contextPct !== null
                ? html`<strong class="cd-meter__pct">${telemetry.contextPct}%</strong>`
                : nothing}
            </span>
          </div>
          <div
            class="cd-meter__track"
            role="progressbar"
            aria-label=${t('convDock.contextWindow')}
            aria-valuemin="0"
            aria-valuemax="100"
            aria-valuenow=${telemetry.contextPct ?? 0}
          >
            <span class="cd-meter__fill" style=${`width:${pctClamped}%`}></span>
          </div>
          <div class="cd-meter__actions">
            <button
              type="button"
              class="cd-chip-btn"
              ?disabled=${!model.hasConversation || telemetry.compacting}
              @click=${() => actions.compactContext()}
            >
              <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polyline points="4 14 10 14 10 20"/><polyline points="20 10 14 10 14 4"/><line x1="14" y1="10" x2="21" y2="3"/><line x1="3" y1="21" x2="10" y2="14"/></svg>
              <span>${telemetry.compacting
                ? t('convDock.compacting')
                : telemetry.compactionScheduled
                  ? t('convDock.compactionScheduled')
                  : t('convDock.compactNow')}</span>
            </button>
            <button
              type="button"
              class="cd-chip-btn"
              ?disabled=${!model.convId}
              @click=${() => actions.openCompactionHistory()}
            >
              <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="10"/><polyline points="12 6 12 12 16 14"/></svg>
              <span>${telemetry.compactionCount && telemetry.compactionCount > 0
                ? t('convDock.compactionHistoryCount', { count: telemetry.compactionCount })
                : t('convDock.compactionHistory')}</span>
            </button>
          </div>
        </div>

        ${telemetry.hasUsage || telemetry.hasCost
          ? html`
            <div class="cd-usage-panel">
              ${telemetry.hasCost
                ? html`
                  <div class="cd-cost-strip">
                    <span class="cd-cost-strip__label">
                      ${telemetry.isSubscriptionOnly
                        ? `${t('finishInfo.quotaPrefix')} · ${t('convDock.sessionCost')} (≈)`
                        : t('convDock.sessionCost')}
                    </span>
                    <div class="cd-cost-strip__vals">
                      ${telemetry.costUsd !== null
                        ? html`<span class="cd-cost-primary">${telemetry.isSubscriptionOnly ? '≈' : ''}${formatUsd(telemetry.costUsd)}</span>`
                        : nothing}
                      ${telemetry.costCny !== null
                        ? html`<span class=${telemetry.costUsd !== null ? 'cd-cost-secondary' : 'cd-cost-primary'}>${telemetry.isSubscriptionOnly && telemetry.costUsd === null ? '≈' : ''}${formatCny(telemetry.costCny)}</span>`
                        : nothing}
                      ${telemetry.cacheSavingsCny !== null && telemetry.cacheSavingsCny > 0
                        ? html`<span class="cd-cost-save" title=${t('convDock.cacheSaved')}>↓${formatCny(telemetry.cacheSavingsCny)}</span>`
                        : nothing}
                    </div>
                  </div>
                `
                : nothing}
              <div class="cd-stat-grid">
                <div class="cd-stat">
                  <span class="cd-stat__k">${t('convDock.tokensInput')}</span>
                  <span class="cd-stat__v">${formatTokens(telemetry.totalInputTokens ?? telemetry.inputTokens)}</span>
                </div>
                <div class="cd-stat">
                  <span class="cd-stat__k">${t('convDock.tokensOutput')}</span>
                  <span class="cd-stat__v">${formatTokens(telemetry.outputTokens)}</span>
                </div>
                <div class="cd-stat">
                  <span class="cd-stat__k">${t('convDock.tokensCache')}</span>
                  <span class="cd-stat__v">
                    ${formatTokens(telemetry.cacheReadTokens)}
                    ${telemetry.cacheHitPct !== null
                      ? html`<em class="cd-stat__sub">${telemetry.cacheHitPct}%</em>`
                      : nothing}
                  </span>
                </div>
                <div class="cd-stat">
                  <span class="cd-stat__k">${t('convDock.tokensThinking')}</span>
                  <span class="cd-stat__v">${formatTokens(telemetry.thinkingTokens)}</span>
                </div>
              </div>
            </div>
          `
          : html`
            <div class="cd-standby-row">
              <span>${t('convDock.telemetryStandby')}</span>
            </div>
          `}
      </div>
    </section>
  `;
}

function renderTodoMark(status: string): TemplateResult {
  if (status === 'completed') {
    return html`<svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="3" stroke-linecap="round" stroke-linejoin="round"><path d="M4 12.5l5 5L20 6.5"/></svg>`;
  }
  if (status === 'in_progress') {
    return html`<svg width="11" height="11" viewBox="0 0 24 24" fill="currentColor"><circle cx="12" cy="12" r="5.5"/></svg>`;
  }
  if (status === 'blocked') {
    return html`<svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round"><circle cx="12" cy="12" r="8.5"/><path d="M6.5 6.5l11 11"/></svg>`;
  }
  return html`<svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.4"><circle cx="12" cy="12" r="8.5"/></svg>`;
}

function renderAgentRow(
  agent: DockAgentEntry,
  state: ConversationDockViewState,
  t: DockTranslate,
  actions: ConversationDockActions,
): TemplateResult {
  const expanded = state.expandedAgentKey === agent.key;
  const stopping = state.stoppingAgentKeys.has(agent.key);
  const elapsed = formatElapsedSeconds(agent.elapsedSeconds);
  return html`
    <div class="cd-agent" data-tone=${agent.tone} data-expanded=${expanded ? 'true' : 'false'}>
      <div class="cd-agent__row">
        <span class="cd-agent__glyph" aria-hidden="true"></span>
        <div class="cd-agent__main">
          <div class="cd-agent__purpose" title=${agent.purpose}>${agent.purpose}</div>
          <div class="cd-agent__meta">
            <span class="cd-agent__status">${agent.statusLabel}</span>
            ${agent.roundCount !== null
              ? html`<span>· ${t('convDock.agentRounds', { count: agent.roundCount })}</span>`
              : nothing}
            ${elapsed ? html`<span>· ${elapsed}</span>` : nothing}
            ${agent.name && agent.name !== agent.purpose
              ? html`<span class="cd-mono cd-truncate">${agent.name}</span>`
              : nothing}
          </div>
        </div>
        <div class="cd-agent__ops">
          ${agent.canInspect
            ? html`
              <button
                type="button"
                class="cd-icon-btn"
                title=${t('convDock.inspectDetail')}
                aria-label=${t('convDock.inspectDetail')}
                aria-expanded=${expanded ? 'true' : 'false'}
                @click=${() => actions.toggleAgentDetail(agent.key)}
              >
                <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="6 9 12 15 18 9"/></svg>
              </button>
            `
            : nothing}
          ${agent.canOpenConversation
            ? html`
              <button
                type="button"
                class="cd-icon-btn"
                title=${t('convDock.openAgentChat')}
                aria-label=${t('convDock.openAgentChat')}
                @click=${() => actions.openAgentConversation(agent.key)}
              >
                <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/><polyline points="15 3 21 3 21 9"/><line x1="10" y1="14" x2="21" y2="3"/></svg>
              </button>
            `
            : nothing}
          ${agent.canStop
            ? html`
              <button
                type="button"
                class="cd-icon-btn cd-icon-btn--danger"
                ?disabled=${stopping}
                title=${stopping ? t('convDock.stopping') : t('convDock.stopAgent')}
                aria-label=${stopping ? t('convDock.stopping') : t('convDock.stopAgent')}
                @click=${() => actions.stopAgent(agent.key)}
              >
                <svg width="12" height="12" viewBox="0 0 24 24" fill="currentColor"><rect x="6" y="6" width="12" height="12" rx="2"/></svg>
              </button>
            `
            : nothing}
        </div>
      </div>
      ${expanded
        ? html`
          <div class="cd-agent__detail">
            ${state.expandedAgentLoading
              ? html`<span class="cd-muted">${t('convDock.loadingDetail')}</span>`
              : state.expandedAgentHtml
                ? unsafeHTML(state.expandedAgentHtml)
                : html`<span class="cd-muted">${t('convDock.noDetail')}</span>`}
          </div>
        `
        : nothing}
    </div>
  `;
}

function renderExecutionSection(
  model: ConversationDockModel,
  state: ConversationDockViewState,
  t: DockTranslate,
  actions: ConversationDockActions,
): TemplateResult | typeof nothing {
  const { execution } = model;
  const hasAnything = Boolean(
    execution.checklist
    || execution.activeAgents.length > 0
    || execution.finishedAgents.length > 0
    || execution.commands.length > 0,
  );
  if (!hasAnything) return nothing;

  const collapsed = Boolean(state.collapsedSections.execution);
  const badge = execution.runningCount > 0
    ? t('convDock.runningCount', { count: execution.runningCount })
    : execution.checklist
      ? `${execution.checklist.done}/${execution.checklist.total}`
      : String(execution.totalCount);

  const checklist = execution.checklist;
  const todoItems = checklist
    ? (state.showAllTodos ? checklist.items : checklist.items.slice(0, TODO_PREVIEW_LIMIT))
    : [];
  const hiddenTodoCount = checklist ? Math.max(0, checklist.items.length - TODO_PREVIEW_LIMIT) : 0;
  const todoPct = checklist && checklist.total > 0
    ? Math.round((checklist.done / checklist.total) * 100)
    : 0;

  return html`
    <section class="cd-card" data-part="execution" data-collapsed=${collapsed ? 'true' : 'false'}>
      ${renderSectionHeader(
        'execution',
        t('convDock.sectionExecution'),
        badge,
        collapsed,
        actions,
        execution.runningCount > 0 ? html`<span class="cd-live-dot" aria-hidden="true"></span>` : nothing,
      )}
      <div class="cd-card__body" id="cd-sec-execution" ?hidden=${collapsed}>
        ${checklist
          ? html`
            <div class="cd-subblock">
              <div class="cd-subblock__head">
                <span class="cd-subblock__label">${t('convDock.planSteps')}</span>
                <span class="cd-pill ${checklist.done === checklist.total ? 'cd-pill--ok' : ''}">
                  ${checklist.done}/${checklist.total}
                </span>
              </div>
              <div class="cd-progress" aria-hidden="true">
                <span class="cd-progress__fill" style=${`width:${todoPct}%`}></span>
              </div>
              <ul class="cd-todo-list">
                ${todoItems.map((item) => html`
                  <li class="cd-todo-item" data-status=${item.status} data-current=${item === checklist.current ? 'true' : 'false'}>
                    <span class="cd-todo-mark" aria-hidden="true">${renderTodoMark(item.status)}</span>
                    <span class="cd-todo-text" title=${item.text}>${item.text}</span>
                  </li>
                `)}
              </ul>
              ${hiddenTodoCount > 0
                ? html`
                  <button type="button" class="cd-text-btn" @click=${() => actions.toggleAllTodos()}>
                    ${state.showAllTodos
                      ? t('convDock.showLess')
                      : t('convDock.showMore', { count: hiddenTodoCount })}
                  </button>
                `
                : nothing}
            </div>
          `
          : nothing}

        ${execution.activeAgents.length > 0 || execution.finishedAgents.length > 0
          ? html`
            <div class="cd-subblock">
              <div class="cd-subblock__head">
                <span class="cd-subblock__label">${t('convDock.subAgents')}</span>
                <span class="cd-pill">${execution.activeAgents.length + execution.finishedAgents.length}</span>
              </div>
              ${execution.activeAgents.length > 0
                ? html`<div class="cd-agent-list">
                    ${execution.activeAgents.map((agent) => renderAgentRow(agent, state, t, actions))}
                  </div>`
                : nothing}
              ${execution.finishedAgents.length > 0
                ? html`
                  <button
                    type="button"
                    class="cd-fold-btn"
                    aria-expanded=${state.showFinishedAgents ? 'true' : 'false'}
                    @click=${() => actions.toggleFinishedAgents()}
                  >
                    <span>${t('convDock.finishedAgents', { count: execution.finishedAgents.length })}</span>
                    <svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polyline points="6 9 12 15 18 9"/></svg>
                  </button>
                  ${state.showFinishedAgents
                    ? html`<div class="cd-agent-list cd-agent-list--history">
                        ${execution.finishedAgents.map((agent) => renderAgentRow(agent, state, t, actions))}
                      </div>`
                    : nothing}
                `
                : nothing}
            </div>
          `
          : nothing}

        ${execution.commands.length > 0
          ? html`
            <div class="cd-subblock">
              <div class="cd-subblock__head">
                <span class="cd-subblock__label">${t('convDock.bgCommands')}</span>
                <span class="cd-pill">${execution.commands.length}</span>
              </div>
              <div class="cd-cmd-list">
                ${execution.commands.map((cmd) => html`
                  <details class="cd-cmd">
                    <summary class="ui-disclosure cd-cmd__summary">
                      <span class="cd-live-dot" aria-hidden="true"></span>
                      <code class="cd-cmd__line">${cmd.command}</code>
                      ${cmd.elapsedSeconds !== null
                        ? html`<span class="cd-cmd__time">${formatElapsedSeconds(cmd.elapsedSeconds)}</span>`
                        : nothing}
                    </summary>
                    <pre class="cd-cmd__full"><code>${cmd.command}</code></pre>
                  </details>
                `)}
              </div>
            </div>
          `
          : nothing}
      </div>
    </section>
  `;
}

function renderAssetIcon(kind: DockDeliverableItem['kind']): TemplateResult {
  if (kind === 'slides') {
    return html`<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M2 3h20"/><path d="M21 3v11a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V3"/><path d="m7 21 5-5 5 5"/></svg>`;
  }
  if (kind === 'video') {
    return html`<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect width="18" height="18" x="3" y="3" rx="2"/><polygon points="10 8 16 12 10 16 10 8"/></svg>`;
  }
  if (kind === 'audio') {
    return html`<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5"/><path d="M15.54 8.46a5 5 0 0 1 0 7.07"/></svg>`;
  }
  if (kind === 'image') {
    return html`<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect width="18" height="18" x="3" y="3" rx="2"/><circle cx="9" cy="9" r="2"/><path d="m21 15-3.086-3.086a2 2 0 0 0-2.828 0L6 21"/></svg>`;
  }
  if (kind === 'file-change') {
    return html`<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><polyline points="14 2 14 8 20 8"/><path d="M10 12.5 8 15l2 2.5"/><path d="m14 12.5 2 2.5-2 2.5"/></svg>`;
  }
  return html`<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><polyline points="14 2 14 8 20 8"/><line x1="9" y1="13" x2="15" y2="13"/><line x1="9" y1="17" x2="15" y2="17"/></svg>`;
}

function renderDeliverableActions(
  item: DockDeliverableItem,
  convId: string,
  t: DockTranslate,
  actions: ConversationDockActions,
): TemplateResult {
  if (item.kind === 'slides' && item.editableSlides && item.path) {
    return html`
      <div class="cd-asset__actions">
        <button
          type="button"
          class="cd-action-pill cd-action-pill--accent"
          @click=${() => actions.openSlideStudio(item.path, convId)}
        >${t('convDock.openSlideStudio')}</button>
        ${item.fileUrl
          ? html`<a class="cd-action-pill" href=${item.fileUrl} download=${item.title}>${t('convDock.download')}</a>`
          : nothing}
      </div>
    `;
  }
  if (item.kind === 'video' && item.fileUrl) {
    return html`
      <div class="cd-asset__actions">
        <button
          type="button"
          class="cd-action-pill cd-action-pill--accent"
          @click=${() => actions.openVideoTheater(item, convId)}
        >${t('convDock.openVideoTheater')}</button>
        <a class="cd-action-pill" href=${item.fileUrl} download=${item.title}>${t('convDock.download')}</a>
      </div>
    `;
  }
  if (item.kind === 'image' && item.fileUrl) {
    return html`
      <div class="cd-asset__actions">
        <button
          type="button"
          class="cd-action-pill"
          @click=${() => actions.previewImage(item)}
        >${t('convDock.preview')}</button>
        <a class="cd-action-pill" href=${item.fileUrl} download=${item.title}>${t('convDock.download')}</a>
      </div>
    `;
  }
  if (item.artifactId) {
    return html`
      <div class="cd-asset__actions">
        <button
          type="button"
          class="cd-action-pill cd-action-pill--accent"
          @click=${() => actions.openArtifact(item.artifactId!)}
        >${t('convDock.preview')}</button>
      </div>
    `;
  }
  if (item.fileUrl) {
    return html`
      <div class="cd-asset__actions">
        <a class="cd-action-pill" href=${item.fileUrl} target="_blank" rel="noopener noreferrer">${t('convDock.preview')}</a>
        <a class="cd-action-pill" href=${item.fileUrl} download=${item.title}>${t('convDock.download')}</a>
      </div>
    `;
  }
  if (item.kind === 'file-change' && item.turnId) {
    return html`
      <div class="cd-asset__actions">
        <button
          type="button"
          class="cd-action-pill"
          @click=${() => actions.scrollToTurn(item.turnId!)}
        >${t('convDock.locateTurn')}</button>
      </div>
    `;
  }
  return html``;
}

function renderDeliverablesSection(
  model: ConversationDockModel,
  state: ConversationDockViewState,
  t: DockTranslate,
  actions: ConversationDockActions,
): TemplateResult | typeof nothing {
  const { deliverables } = model;
  if (deliverables.items.length === 0) return nothing;

  const collapsed = Boolean(state.collapsedSections.deliverables);
  const nonZeroGroups = (['slides', 'media', 'docs', 'files'] as const).filter(
    (g) => deliverables.counts[g] > 0,
  );
  const activeFilter: DockAssetFilter = state.assetFilter !== 'all' && deliverables.counts[state.assetFilter] === 0
    ? 'all'
    : state.assetFilter;
  const visible = activeFilter === 'all'
    ? deliverables.items
    : deliverables.items.filter((item) => item.filterGroup === activeFilter);

  const filterLabel = (group: DockAssetFilter): string => {
    if (group === 'all') return t('convDock.filterAll');
    if (group === 'slides') return t('convDock.filterSlides');
    if (group === 'media') return t('convDock.filterMedia');
    if (group === 'docs') return t('convDock.filterDocs');
    return t('convDock.filterFiles');
  };

  return html`
    <section class="cd-card" data-part="deliverables" data-collapsed=${collapsed ? 'true' : 'false'}>
      ${renderSectionHeader(
        'deliverables',
        t('convDock.sectionDeliverables'),
        String(deliverables.items.length),
        collapsed,
        actions,
        html`
          <button
            type="button"
            class="cd-head-link"
            @click=${() => actions.openArtifactsLibrary()}
          >${t('convDock.library')}</button>
        `,
      )}
      <div class="cd-card__body" id="cd-sec-deliverables" ?hidden=${collapsed}>
        ${nonZeroGroups.length > 1
          ? html`
            <div class="cd-filter-row" role="tablist" aria-label=${t('convDock.sectionDeliverables')}>
              ${(['all', ...nonZeroGroups] as const).map((group) => html`
                <button
                  type="button"
                  role="tab"
                  class="cd-filter-pill"
                  aria-selected=${activeFilter === group ? 'true' : 'false'}
                  @click=${() => actions.setAssetFilter(group)}
                >${filterLabel(group)} <span>${deliverables.counts[group]}</span></button>
              `)}
            </div>
          `
          : nothing}
        <div class="cd-asset-list">
          ${visible.map((item) => html`
            <article class="cd-asset" data-kind=${item.kind}>
              <div class="cd-asset__top">
                <span class="cd-asset__icon" aria-hidden="true">${renderAssetIcon(item.kind)}</span>
                <div class="cd-asset__info">
                  <div class="cd-asset__title" title=${item.path || item.title}>${item.title}</div>
                  ${item.subtitle
                    ? html`<div class="cd-asset__sub" title=${item.path}>${item.subtitle}</div>`
                    : nothing}
                </div>
                <span class="cd-asset__badge" data-change=${item.changeKind || ''}>${item.badge}</span>
              </div>
              ${item.additions !== null && item.additions !== undefined || item.deletions !== null && item.deletions !== undefined
                ? html`
                  <div class="cd-diff-nums">
                    ${item.additions ? html`<span class="cd-diff-add">+${item.additions}</span>` : nothing}
                    ${item.deletions ? html`<span class="cd-diff-del">-${item.deletions}</span>` : nothing}
                  </div>
                `
                : nothing}
              ${renderDeliverableActions(item, model.convId, t, actions)}
            </article>
          `)}
        </div>
      </div>
    </section>
  `;
}

function renderContextSection(
  model: ConversationDockModel,
  state: ConversationDockViewState,
  t: DockTranslate,
  actions: ConversationDockActions,
): TemplateResult {
  const { context } = model;
  const collapsed = Boolean(state.collapsedSections.context);
  const tools = state.showAllTools ? context.tools : context.tools.slice(0, TOOLS_PREVIEW_LIMIT);
  const hiddenTools = Math.max(0, context.tools.length - TOOLS_PREVIEW_LIMIT);
  const badge = context.roots.length > 0
    ? String(context.roots.length)
    : context.tools.length > 0
      ? String(context.tools.length)
      : '';

  return html`
    <section class="cd-card" data-part="context" data-collapsed=${collapsed ? 'true' : 'false'}>
      ${renderSectionHeader(
        'context',
        t('convDock.sectionContext'),
        badge,
        collapsed,
        actions,
      )}
      <div class="cd-card__body" id="cd-sec-context" ?hidden=${collapsed}>
        <div class="cd-subblock">
          <div class="cd-subblock__head">
            <span class="cd-subblock__label">${t('convDock.workspaceLabel')}</span>
            <div class="cd-subblock__ops">
              ${context.hasProjectBrain
                ? html`<button type="button" class="cd-head-link" @click=${() => actions.openProjectBrain()}>${t('convDock.projectBrain')}</button>`
                : nothing}
              <button type="button" class="cd-head-link" @click=${() => actions.openProjectModal()}>
                ${context.roots.length > 0 ? t('convDock.manage') : t('convDock.attachProject')}
              </button>
            </div>
          </div>
          ${context.roots.length > 0
            ? html`
              <div class="cd-root-list">
                ${context.roots.map((root) => html`
                  <div class="cd-root" title=${root.path || root.short}>
                    <span class="cd-root__icon" aria-hidden="true">
                      ${root.readOnly
                        ? html`<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect width="18" height="11" x="3" y="11" rx="2"/><path d="M7 11V7a5 5 0 0 1 10 0v4"/></svg>`
                        : html`<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z"/></svg>`}
                    </span>
                    <span class="cd-root__path">
                      <span class="cd-mono">${root.short || root.path}</span>
                      ${root.branch
                        ? html`<span class="cd-branch-chip"><svg width="10" height="10" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M6 3v12"/><circle cx="6" cy="18" r="3"/><circle cx="18" cy="6" r="3"/><path d="M18 9a9 9 0 0 1-9 9"/></svg>${root.branch}</span>`
                        : nothing}
                    </span>
                  </div>
                `)}
              </div>
            `
            : html`<p class="cd-quiet-note">${t('convDock.noWorkspace')}</p>`}
        </div>

        ${context.tools.length > 0
          ? html`
            <div class="cd-subblock">
              <div class="cd-subblock__head">
                <span class="cd-subblock__label">${t('convDock.activeTools')}</span>
                <button
                  type="button"
                  class="cd-head-link"
                  @click=${(ev: Event) => actions.openToolsPopover(ev.currentTarget as HTMLElement)}
                >${t('convDock.configure')}</button>
              </div>
              <div class="cd-chip-wrap">
                ${tools.map((tool) => html`
                  <span class="cd-tool-chip" title=${tool.label}>${tool.label}</span>
                `)}
                ${hiddenTools > 0
                  ? html`
                    <button type="button" class="cd-tool-chip cd-tool-chip--more" @click=${() => actions.toggleAllTools()}>
                      ${state.showAllTools ? t('convDock.showLess') : `+${hiddenTools}`}
                    </button>
                  `
                  : nothing}
              </div>
            </div>
          `
          : nothing}

        ${context.citations.length > 0
          ? html`
            <div class="cd-subblock">
              <div class="cd-subblock__head">
                <span class="cd-subblock__label">${t('convDock.sourcesLabel')}</span>
                <span class="cd-pill">${context.citations.length}</span>
              </div>
              <ul class="cd-cite-list">
                ${context.citations.slice(0, CITATIONS_PREVIEW_LIMIT).map((cite) => html`
                  <li class="cd-cite">
                    ${cite.url
                      ? html`
                        <a class="cd-cite__link" href=${cite.url} target="_blank" rel="noopener noreferrer" title=${cite.url}>
                          <span class="cd-cite__title">${cite.label}</span>
                          ${cite.detail ? html`<span class="cd-cite__domain">${cite.detail}</span>` : nothing}
                        </a>
                      `
                      : html`
                        <button
                          type="button"
                          class="cd-cite__link"
                          @click=${() => cite.turnId && actions.scrollToTurn(cite.turnId)}
                        >
                          <span class="cd-cite__title">${cite.label}</span>
                          ${cite.detail ? html`<span class="cd-cite__domain">${cite.detail}</span>` : nothing}
                        </button>
                      `}
                  </li>
                `)}
              </ul>
            </div>
          `
          : nothing}

        <div class="cd-quick-links">
          <button type="button" class="cd-chip-btn" @click=${() => actions.openMemoryModal()}>
            <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 18V5"/><path d="M15 13a4.17 4.17 0 0 1-3-4 4.17 4.17 0 0 1-3 4"/><path d="M17.598 6.5A3 3 0 1 0 12 5a3 3 0 1 0-5.598 1.5"/></svg>
            <span>${t('convDock.memory')}</span>
          </button>
          ${model.convId && (context.workingFactsCount > 0 || context.staleWorkingFactsCount > 0)
            ? html`
              <button
                type="button"
                class=${context.staleWorkingFactsCount > 0 ? 'cd-chip-btn cd-chip-btn--warn' : 'cd-chip-btn'}
                data-part="working-facts"
                @click=${() => actions.openWorkingFacts()}
              >
                <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><polyline points="14 2 14 8 20 8"/></svg>
                <span>${t('convDock.workingFacts')}</span>
                <span class=${context.staleWorkingFactsCount > 0 ? 'cd-chip-badge cd-chip-badge--warn' : 'cd-chip-badge'}>
                  ${context.staleWorkingFactsCount > 0 ? context.staleWorkingFactsCount : context.workingFactsCount}
                </span>
              </button>
            `
            : nothing}
          <button type="button" class="cd-chip-btn" @click=${() => actions.openResources()}>
            <span class="cd-res-dot" data-tone=${context.resourceTone} aria-hidden="true"></span>
            <span>${context.resourceSummary || t('convDock.resources')}</span>
          </button>
        </div>

        <button type="button" class="cd-inspector-btn" @click=${() => actions.openInspector()}>
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M9 9V8a3 3 0 0 1 6 0v1"/><path d="M8 9h8a1 1 0 0 1 1 1v5a5 5 0 0 1-10 0v-5a1 1 0 0 1 1-1"/><path d="M12 14v6"/><path d="M3 13h4M17 13h4"/></svg>
          <span>${t('convDock.traceInspector')}</span>
          <svg class="cd-inspector-btn__arrow" width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M5 12h14"/><path d="m12 5 7 7-7 7"/></svg>
        </button>
      </div>
    </section>
  `;
}

export function renderConversationDockView(
  props: ConversationDockViewProps,
  actions: ConversationDockActions,
): TemplateResult {
  const { model, state, t } = props;
  const hasExec = Boolean(
    model.execution.checklist
    || model.execution.activeAgents.length > 0
    || model.execution.finishedAgents.length > 0
    || model.execution.commands.length > 0,
  );
  const hasAssets = model.deliverables.items.length > 0;
  const showJumpStrip = hasExec || hasAssets;

  return html`
    <div
      class="cd-resize-handle"
      role="separator"
      tabindex="0"
      aria-orientation="vertical"
      aria-label=${t('convDock.resizeHandle')}
      aria-valuemin="280"
      aria-valuemax="480"
      aria-valuenow=${state.widthPx}
      @pointerdown=${(ev: PointerEvent) => actions.startResize(ev)}
      @dblclick=${() => actions.resetResize()}
      @keydown=${(ev: KeyboardEvent) => {
        if (ev.key === 'ArrowLeft') { ev.preventDefault(); actions.stepResize(16); }
        else if (ev.key === 'ArrowRight') { ev.preventDefault(); actions.stepResize(-16); }
        else if (ev.key === 'Home') { ev.preventDefault(); actions.resetResize(); }
      }}
    ></div>
    <header class="cd-head" data-part="header">
      <div class="cd-head__title-group">
        <span class="cd-head__title">${t('convDock.title')}</span>
        ${model.hasLiveWork
          ? html`<span class="cd-live-pill"><span class="cd-live-dot" aria-hidden="true"></span>${t('convDock.statusLive')}</span>`
          : nothing}
      </div>
      <div class="cd-head__actions">
        <button
          type="button"
          class="cd-icon-btn"
          title=${t('convDock.traceInspector')}
          aria-label=${t('convDock.traceInspector')}
          @click=${() => actions.openInspector()}
        >
          <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M9 9V8a3 3 0 0 1 6 0v1"/><path d="M8 9h8a1 1 0 0 1 1 1v5a5 5 0 0 1-10 0v-5a1 1 0 0 1 1-1"/><path d="M12 14v6"/><path d="M3 13h4M17 13h4"/></svg>
        </button>
        <button
          type="button"
          class="cd-icon-btn"
          title=${t('convDock.collapse')}
          aria-label=${t('convDock.collapse')}
          @click=${() => actions.close()}
        >
          <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>
        </button>
      </div>
    </header>
    ${showJumpStrip
      ? html`
        <nav class="cd-jump" aria-label=${t('convDock.quickJump')}>
          <button type="button" class="cd-jump__btn" @click=${() => actions.scrollToSection('telemetry')}>
            ${t('convDock.tabTelemetry')}
          </button>
          ${hasExec
            ? html`
              <button type="button" class="cd-jump__btn" @click=${() => actions.scrollToSection('execution')}>
                ${t('convDock.tabExecution')}
                <span class="cd-jump__count">${model.execution.runningCount || model.execution.totalCount}</span>
              </button>
            `
            : nothing}
          ${hasAssets
            ? html`
              <button type="button" class="cd-jump__btn" @click=${() => actions.scrollToSection('deliverables')}>
                ${t('convDock.tabDeliverables')}
                <span class="cd-jump__count">${model.deliverables.items.length}</span>
              </button>
            `
            : nothing}
          <button type="button" class="cd-jump__btn" @click=${() => actions.scrollToSection('context')}>
            ${t('convDock.tabContext')}
          </button>
        </nav>
      `
      : nothing}
    <div class="cd-scroll" data-part="body" data-density=${model.richMode ? 'rich' : 'minimal'}>
      ${renderTelemetrySection(model, state, t, actions)}
      ${renderExecutionSection(model, state, t, actions)}
      ${renderDeliverablesSection(model, state, t, actions)}
      ${renderContextSection(model, state, t, actions)}
    </div>
  `;
}
