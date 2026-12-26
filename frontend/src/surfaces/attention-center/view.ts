/**
 * Pure declarative `lit-html` view for the unified Attention Center (`attention-center`).
 *
 * Shared verbatim by Classic Mode's slide-over drawer (`variant="drawer"`) and
 * Game UI Mode's Owner Command Desk Inbox tab (`variant="embedded"`).
 * Zero `.innerHTML` concatenation; all interactive controls preserve DOM identity
 * and draft text across live PushHub repaints.
 */
import { html, nothing, type TemplateResult } from '../runtime';
import type {
  AttentionCounts,
  AttentionItem,
  AttentionLeadHealth,
  AttentionLeadPhase,
  AttentionOperationsSnapshot,
  AttentionOption,
  AttentionQueueBacklog,
  AttentionQueueBreakdownItem,
  AttentionQueueHeadStatus,
  AttentionTier,
  AttentionWorkerFailure,
  AttentionWorkerFailureStatus,
} from '../../api/endpoint-registry/attention';
import type { AttentionStoreStatus } from '../../core/attention-store';

export type AttentionTab = 'action' | 'leads' | 'failures' | 'queues' | 'updates';
export type AttentionSurfaceVariant = 'drawer' | 'embedded';

export interface AttentionCenterViewState {
  readonly tab: AttentionTab;
  readonly scopeFilter: string;
  readonly focusedItemId: string | null;
  readonly drafts: ReadonlyMap<string, string>;
  readonly openReplyIds: ReadonlySet<string>;
  readonly itemErrors: ReadonlyMap<string, string>;
  readonly busyItemIds: ReadonlySet<string>;
}

export interface AttentionCenterActions {
  readonly onSelectTab: (tab: AttentionTab) => void;
  readonly onSelectScope: (scopeKey: string) => void;
  readonly onRefresh: () => void;
  readonly onClose?: () => void;
  readonly onDraftChange: (itemId: string, value: string) => void;
  readonly onToggleReplyBox: (itemId: string) => void;
  readonly onAnswerOption: (item: AttentionItem, answerText: string) => void;
  readonly onAnswerFreeText: (item: AttentionItem) => void;
  readonly onConfirmDefault: (item: AttentionItem) => void;
  readonly onDismissQuestion: (item: AttentionItem) => void;
  readonly onBulkConfirmDefault: (questionIds: readonly string[], conversationId?: string) => void;
  readonly onBulkDismissQuestions: (questionIds: readonly string[], conversationId?: string) => void;
  readonly onApprove: (item: AttentionItem) => void;
  readonly onDeny: (item: AttentionItem) => void;
  readonly onSendStdin: (item: AttentionItem, eof: boolean) => void;
  readonly onResolveRedline: (item: AttentionItem, optionId: string) => void;
  readonly onRecheck: (item: AttentionItem) => void;
  readonly onSendReply: (item: AttentionItem) => void;
  readonly onMarkRead: (item: AttentionItem) => void;
  readonly onAcknowledge: (item: AttentionItem) => void;
  readonly onClearPendingQueue: (conversationId: string) => void;
  readonly onReviveLead: (lead: AttentionLeadHealth) => void;
  readonly onSyncIntegrationBranch: (projectPath: string, busyKey: string) => void;
  readonly onRetryFailedWorker: (failure: AttentionWorkerFailure) => void;
  readonly onArchiveFailedWorker: (failure: AttentionWorkerFailure) => void;
  readonly onOpenConversation?: (item: AttentionItem) => void;
  readonly onOpenOpsConversation?: (conversationId: string, meta?: { title?: string; projectPath?: string }) => void;
  readonly onLocatePerson?: (conversationId: string) => void;
}

export interface AttentionCenterViewProps {
  readonly variant: AttentionSurfaceVariant;
  readonly status: AttentionStoreStatus;
  readonly error: string | null;
  readonly items: readonly AttentionItem[];
  readonly counts: AttentionCounts;
  readonly operations: AttentionOperationsSnapshot;
  readonly now: number;
  readonly state: AttentionCenterViewState;
  readonly actions: AttentionCenterActions;
  readonly canLocatePerson: boolean;
  readonly t: (key: string, vars?: Record<string, string | number>) => string;
}

const ACTION_TIERS: ReadonlySet<AttentionTier> = new Set([
  'blocking_gate',
  'decision',
  'owner_action',
]);

const URGENT_LEAD_PHASES: ReadonlySet<AttentionLeadPhase> = new Set([
  'stalled_fault',
  'queue_jammed',
  'blocked_dirty_checkout',
  'waiting_human_gate',
]);

export function tabForTier(tier: AttentionTier): AttentionTab {
  return ACTION_TIERS.has(tier) ? 'action' : 'updates';
}

function normalizeOptions(raw: AttentionItem['options']): AttentionOption[] {
  if (!Array.isArray(raw)) return [];
  const out: AttentionOption[] = [];
  raw.forEach((entry, idx) => {
    if (typeof entry === 'string') {
      const label = entry.trim();
      if (label) out.push({ id: String(idx + 1), label });
    } else if (entry && typeof entry === 'object') {
      const label = String(entry.label || '').trim();
      const id = String(entry.id || idx + 1).trim();
      if (label) {
        out.push({
          id: id || String(idx + 1),
          label,
          ...(entry.description ? { description: String(entry.description) } : {}),
        });
      }
    }
  });
  return out;
}

function relativeTime(atMs: number, nowMs: number, translate: AttentionCenterViewProps['t']): string {
  if (!atMs || atMs <= 0) return '';
  const diffMin = Math.max(0, Math.floor((nowMs - atMs) / 60_000));
  if (diffMin < 1) return translate('attention.time.now');
  if (diffMin < 60) return translate('attention.time.minutes', { count: diffMin });
  const hours = Math.floor(diffMin / 60);
  if (hours < 48) return translate('attention.time.hours', { count: hours });
  return translate('attention.time.days', { count: Math.floor(hours / 24) });
}

function shortProjectName(projectPath: string): string {
  const trimmed = String(projectPath || '').replace(/[/\\]+$/, '');
  if (!trimmed) return '';
  const parts = trimmed.split(/[/\\]/).filter(Boolean);
  return parts[parts.length - 1] || trimmed;
}

function tierLabelKey(tier: AttentionTier): string {
  switch (tier) {
    case 'blocking_gate': return 'attention.tier.blocking_gate';
    case 'decision': return 'attention.tier.decision';
    case 'owner_action': return 'attention.tier.owner_action';
    case 'exception': return 'attention.tier.exception';
    case 'deliverable': return 'attention.tier.deliverable';
    default: return 'attention.tier.owner_action';
  }
}

function kindLabelKey(kind: AttentionItem['kind']): string {
  switch (kind) {
    case 'ask_human': return 'attention.kind.ask_human';
    case 'request_user_decision': return 'attention.kind.request_user_decision';
    case 'write_approval': return 'attention.kind.write_approval';
    case 'stdin_request': return 'attention.kind.stdin_request';
    case 'board_owner_action': return 'attention.kind.board_owner_action';
    case 'dangling_decision': return 'attention.kind.dangling_decision';
    case 'overdue_commitment': return 'attention.kind.overdue_commitment';
    case 'blocked_report': return 'attention.kind.blocked_report';
    case 'decision_report': return 'attention.kind.decision_report';
    case 'delivery_report': return 'attention.kind.delivery_report';
    case 'dag_redline': return 'attention.kind.dag_redline';
    case 'lifecycle_approval': return 'attention.kind.lifecycle_approval';
    case 'outbox_draft': return 'attention.kind.outbox_draft';
    case 'owner_attention_record': return 'attention.kind.owner_attention_record';
    default: return 'attention.kind.owner_attention_record';
  }
}

function leadPhaseLabelKey(phase: AttentionLeadPhase): string {
  switch (phase) {
    case 'running': return 'attention.phase.running';
    case 'waiting_human_gate': return 'attention.phase.waiting_human_gate';
    case 'blocked_dirty_checkout': return 'attention.phase.blocked_dirty_checkout';
    case 'blocked_owner_decision': return 'attention.phase.blocked_owner_decision';
    case 'blocked_external': return 'attention.phase.blocked_external';
    case 'queue_jammed': return 'attention.phase.queue_jammed';
    case 'goal_gap_ready': return 'attention.phase.goal_gap_ready';
    case 'idle_clean': return 'attention.phase.idle_clean';
    case 'stalled_fault': return 'attention.phase.stalled_fault';
    default: return 'attention.phase.idle_clean';
  }
}

function leadPhaseTone(phase: AttentionLeadPhase): 'danger' | 'warn' | 'accent' | 'good' | 'muted' {
  switch (phase) {
    case 'stalled_fault':
    case 'queue_jammed':
    case 'blocked_dirty_checkout':
      return 'danger';
    case 'waiting_human_gate':
    case 'blocked_owner_decision':
    case 'blocked_external':
      return 'warn';
    case 'goal_gap_ready':
      return 'accent';
    case 'running':
      return 'good';
    case 'idle_clean':
    default:
      return 'muted';
  }
}

function roleLabelKey(role: AttentionLeadHealth['role'] | AttentionQueueBacklog['role']): string {
  switch (role) {
    case 'global_router': return 'attention.role.global_router';
    case 'project_coordinator': return 'attention.role.project_coordinator';
    case 'watchdog': return 'attention.role.watchdog';
    case 'chat':
    default: return 'attention.role.chat';
  }
}

function failureStatusLabelKey(status: AttentionWorkerFailureStatus): string {
  switch (status) {
    case 'failed': return 'attention.failure.status.failed';
    case 'orphaned': return 'attention.failure.status.orphaned';
    case 'stalled': return 'attention.failure.status.stalled';
    default: return 'attention.failure.status.failed';
  }
}

function queueHeadLabelKey(headStatus: AttentionQueueHeadStatus): string {
  switch (headStatus) {
    case 'running': return 'attention.queue.head.running';
    case 'leased': return 'attention.queue.head.leased';
    case 'idle': return 'attention.queue.head.idle';
    case 'blocked_gate': return 'attention.queue.head.blocked_gate';
    default: return 'attention.queue.head.idle';
  }
}

function scopeKeyOf(item: AttentionItem): string {
  const source = item?.source;
  if (!source) return 'scope:unknown';
  if (source.projectPath) return `proj:${source.projectPath}`;
  if (source.scope === 'system') return 'sys:lifecycle';
  if (source.scope === 'channel') return `ch:${source.thread || source.scopeLabel}`;
  if (source.conversationId) return `conv:${source.conversationId}`;
  return `scope:${source.scopeLabel || source.scope || 'unknown'}`;
}

function isTriageableQuestion(item: AttentionItem): boolean {
  return (item.kind === 'ask_human' || item.kind === 'request_user_decision')
    && !item.blocking
    && Boolean(item.source?.guidanceId);
}

function renderBreakdownPills(breakdown: readonly AttentionQueueBreakdownItem[]): TemplateResult | typeof nothing {
  if (!breakdown.length) return nothing;
  return html`
    <div class="ac-ops-pills" data-part="queue-breakdown">
      ${breakdown.map(
        (entry) => html`<span class="ac-ops-pill" data-queue-kind=${entry.kind}>${entry.kind} × ${entry.count}</span>`,
      )}
    </div>
  `;
}

function renderReplyComposer(
  item: AttentionItem,
  draft: string,
  busy: boolean,
  actions: AttentionCenterActions,
  placeholder: string,
  submitLabel: string,
  onSubmit: () => void,
): TemplateResult {
  return html`
    <div class="ac-composer" data-part="composer">
      <textarea
        class="ac-textarea"
        rows="2"
        .value=${draft}
        placeholder=${placeholder}
        ?disabled=${busy}
        @input=${(e: Event) => actions.onDraftChange(item.id, (e.target as HTMLTextAreaElement).value)}
        @keydown=${(e: KeyboardEvent) => {
          if ((e.metaKey || e.ctrlKey) && e.key === 'Enter' && !busy && draft.trim()) {
            e.preventDefault();
            onSubmit();
          }
        }}
      ></textarea>
      <div class="ac-composer-actions">
        <button
          type="button"
          class="ac-btn ac-btn--primary"
          data-attention-action="submit-text"
          ?disabled=${busy || !draft.trim()}
          @click=${onSubmit}
        >${submitLabel}</button>
      </div>
    </div>
  `;
}

function renderCardBody(
  item: AttentionItem,
  state: AttentionCenterViewState,
  actions: AttentionCenterActions,
  translate: AttentionCenterViewProps['t'],
): TemplateResult {
  const busy = state.busyItemIds.has(item.id);
  const draft = state.drafts.get(item.id) ?? '';
  const replyOpen = state.openReplyIds.has(item.id);

  if (item.kind === 'ask_human' || item.kind === 'request_user_decision') {
    const options = normalizeOptions(item.options);
    const questionText = (item.question || item.headline || '').trim();
    const defaultVal = (item.defaultText || '').trim();
    const recVal = (item.recommendation || '').trim();
    const showConfirmDefault = item.actions.includes('confirm_default')
      && !item.blocking
      && Boolean(defaultVal || recVal);
    const showDismiss = !item.blocking && Boolean(item.source.guidanceId);

    return html`
      ${questionText && questionText !== item.headline
        ? html`<p class="ac-card-body">${questionText}</p>`
        : nothing}
      ${recVal
        ? html`<div class="ac-callout ac-callout--recommendation">
            <span class="ac-callout-label">${translate('attention.label.recommendation')}</span>
            <span class="ac-callout-text">${recVal}</span>
          </div>`
        : nothing}
      ${defaultVal && defaultVal !== recVal
        ? html`<div class="ac-callout ac-callout--default">
            <span class="ac-callout-label">${translate('attention.label.defaultPlan')}</span>
            <span class="ac-callout-text">${defaultVal}</span>
          </div>`
        : nothing}
      ${options.length > 0
        ? html`<div class="ac-options" role="group" aria-label=${translate('attention.label.options')}>
            ${options.map(
              (opt) => html`
                <button
                  type="button"
                  class="ac-option-btn"
                  data-attention-action="choose-option"
                  data-option-id=${opt.id}
                  ?disabled=${busy}
                  @click=${() => actions.onAnswerOption(item, opt.label)}
                >
                  <span class="ac-option-label">${opt.label}</span>
                  ${opt.description ? html`<span class="ac-option-desc">${opt.description}</span>` : nothing}
                </button>
              `,
            )}
          </div>`
        : nothing}
      <div class="ac-actions">
        ${showConfirmDefault
          ? html`<button
              type="button"
              class="ac-btn ac-btn--primary"
              data-attention-action="confirm-default"
              ?disabled=${busy}
              @click=${() => actions.onConfirmDefault(item)}
            >${translate('attention.action.confirmDefault')}</button>`
          : nothing}
        ${options.length > 0
          ? html`<button
              type="button"
              class="ac-btn"
              data-attention-action="toggle-custom-reply"
              aria-expanded=${replyOpen ? 'true' : 'false'}
              ?disabled=${busy}
              @click=${() => actions.onToggleReplyBox(item.id)}
            >${translate('attention.action.customAnswer')}</button>`
          : nothing}
        ${showDismiss
          ? html`<button
              type="button"
              class="ac-btn"
              data-attention-action="dismiss-question"
              ?disabled=${busy}
              @click=${() => actions.onDismissQuestion(item)}
            >${translate('attention.action.dismiss')}</button>`
          : nothing}
      </div>
      ${options.length === 0 || replyOpen
        ? renderReplyComposer(
            item,
            draft,
            busy,
            actions,
            translate('attention.placeholder.answer'),
            translate('attention.action.submitDecision'),
            () => actions.onAnswerFreeText(item),
          )
        : nothing}
    `;
  }

  if (item.kind === 'write_approval' || item.kind === 'lifecycle_approval') {
    const context = (item.context || '').trim();
    return html`
      ${context && context !== item.headline
        ? html`<p class="ac-card-context">${context}</p>`
        : nothing}
      ${item.source.toolName || item.source.lifecycleAction
        ? html`<p class="ac-card-meta-line">
            <code>${item.source.toolName || item.source.lifecycleAction}</code>
          </p>`
        : nothing}
      <div class="ac-actions">
        <button
          type="button"
          class="ac-btn ac-btn--primary"
          data-attention-action="approve"
          ?disabled=${busy}
          @click=${() => actions.onApprove(item)}
        >${translate('attention.action.approve')}</button>
        <button
          type="button"
          class="ac-btn ac-btn--danger"
          data-attention-action="deny"
          ?disabled=${busy}
          @click=${() => actions.onDeny(item)}
        >${translate('attention.action.deny')}</button>
      </div>
    `;
  }

  if (item.kind === 'stdin_request') {
    const prompt = (item.context || '').trim();
    return html`
      ${prompt && prompt !== item.headline
        ? html`<p class="ac-card-context">${prompt}</p>`
        : nothing}
      <div class="ac-composer" data-part="stdin-composer">
        <input
          type="text"
          class="ac-input"
          .value=${draft}
          placeholder=${translate('attention.placeholder.stdin')}
          ?disabled=${busy}
          @input=${(e: Event) => actions.onDraftChange(item.id, (e.target as HTMLInputElement).value)}
          @keydown=${(e: KeyboardEvent) => {
            if (e.key === 'Enter' && !busy) {
              e.preventDefault();
              actions.onSendStdin(item, false);
            }
          }}
        />
        <div class="ac-actions">
          <button
            type="button"
            class="ac-btn ac-btn--primary"
            data-attention-action="send-stdin"
            ?disabled=${busy}
            @click=${() => actions.onSendStdin(item, false)}
          >${translate('attention.action.sendStdin')}</button>
          <button
            type="button"
            class="ac-btn"
            data-attention-action="send-eof"
            ?disabled=${busy}
            @click=${() => actions.onSendStdin(item, true)}
          >${translate('attention.action.sendEof')}</button>
        </div>
      </div>
    `;
  }

  if (item.kind === 'dag_redline') {
    const options = normalizeOptions(item.options);
    const context = (item.context || '').trim();
    return html`
      ${context ? html`<p class="ac-card-context">${context}</p>` : nothing}
      <div class="ac-options" role="group" aria-label=${translate('attention.label.options')}>
        ${options.map(
          (opt) => html`
            <button
              type="button"
              class="ac-option-btn"
              data-attention-action="resolve-redline"
              data-option-id=${opt.id}
              ?disabled=${busy}
              @click=${() => actions.onResolveRedline(item, opt.id)}
            >
              <span class="ac-option-label">${opt.label}</span>
              ${opt.description ? html`<span class="ac-option-desc">${opt.description}</span>` : nothing}
            </button>
          `,
        )}
      </div>
    `;
  }

  if (item.kind === 'outbox_draft') {
    const text = (item.context || '').trim();
    return html`
      ${text ? html`<blockquote class="ac-quote">${text}</blockquote>` : nothing}
      <div class="ac-actions">
        <button
          type="button"
          class="ac-btn ac-btn--primary"
          data-attention-action="approve-outbox"
          ?disabled=${busy}
          @click=${() => actions.onApprove(item)}
        >${translate('attention.action.approveSend')}</button>
        <button
          type="button"
          class="ac-btn ac-btn--danger"
          data-attention-action="discard-outbox"
          ?disabled=${busy}
          @click=${() => actions.onDeny(item)}
        >${translate('attention.action.discardDraft')}</button>
      </div>
    `;
  }

  if (item.kind === 'board_owner_action') {
    const whatToDo = (item.whatToDo || '').trim();
    const context = (item.context || '').trim();
    const check = (item.checkCondition || '').trim();
    return html`
      ${whatToDo
        ? html`<div class="ac-callout ac-callout--action">
            <span class="ac-callout-label">${translate('attention.label.whatToDo')}</span>
            <span class="ac-callout-text">${whatToDo}</span>
          </div>`
        : nothing}
      ${context ? html`<p class="ac-card-context">${context}</p>` : nothing}
      ${check
        ? html`<details class="ac-details">
            <summary class="ui-disclosure ac-details-summary">${translate('attention.label.checkCondition')}</summary>
            <code class="ac-details-code">${check}</code>
          </details>`
        : nothing}
      <div class="ac-actions">
        ${item.source.projectPath
          ? html`<button
              type="button"
              class="ac-btn ac-btn--primary"
              data-attention-action="recheck"
              ?disabled=${busy}
              @click=${() => actions.onRecheck(item)}
            >${translate('attention.action.handledRecheck')}</button>`
          : nothing}
        ${item.source.conversationId
          ? html`<button
              type="button"
              class="ac-btn"
              data-attention-action="toggle-reply"
              aria-expanded=${replyOpen ? 'true' : 'false'}
              ?disabled=${busy}
              @click=${() => actions.onToggleReplyBox(item.id)}
            >${translate('attention.action.sendDirective')}</button>`
          : nothing}
      </div>
      ${replyOpen
        ? renderReplyComposer(
            item,
            draft,
            busy,
            actions,
            translate('attention.placeholder.directive'),
            translate('attention.action.send'),
            () => actions.onSendReply(item),
          )
        : nothing}
    `;
  }

  if (item.kind === 'dangling_decision') {
    const whatToDo = (item.whatToDo || '').trim();
    return html`
      <p class="ac-card-warning">${translate('coordinatorProgress.danglingNotice')}</p>
      ${whatToDo ? html`<p class="ac-card-context">${whatToDo}</p>` : nothing}
      <div class="ac-actions">
        ${item.source.projectPath
          ? html`<button
              type="button"
              class="ac-btn ac-btn--primary"
              data-attention-action="recheck-dangling"
              ?disabled=${busy}
              @click=${() => actions.onRecheck(item)}
            >${translate('coordinatorProgress.reviveRow.dangling')}</button>`
          : nothing}
        ${item.source.conversationId
          ? html`<button
              type="button"
              class="ac-btn"
              data-attention-action="toggle-reply"
              aria-expanded=${replyOpen ? 'true' : 'false'}
              ?disabled=${busy}
              @click=${() => actions.onToggleReplyBox(item.id)}
            >${translate('attention.action.sendDirective')}</button>`
          : nothing}
      </div>
      ${replyOpen
        ? renderReplyComposer(
            item,
            draft,
            busy,
            actions,
            translate('attention.placeholder.directive'),
            translate('attention.action.send'),
            () => actions.onSendReply(item),
          )
        : nothing}
    `;
  }

  if (item.kind === 'overdue_commitment') {
    const slips = item.source.slips ?? 0;
    return html`
      ${slips > 0
        ? html`<p class="ac-card-context">${translate('attention.label.slips', { count: slips })}</p>`
        : nothing}
      <div class="ac-actions">
        ${item.source.conversationId
          ? html`<button
              type="button"
              class="ac-btn"
              data-attention-action="toggle-reply"
              aria-expanded=${replyOpen ? 'true' : 'false'}
              ?disabled=${busy}
              @click=${() => actions.onToggleReplyBox(item.id)}
            >${translate('attention.action.sendDirective')}</button>`
          : nothing}
      </div>
      ${replyOpen
        ? renderReplyComposer(
            item,
            draft,
            busy,
            actions,
            translate('attention.placeholder.directive'),
            translate('attention.action.send'),
            () => actions.onSendReply(item),
          )
        : nothing}
    `;
  }

  if (
    item.kind === 'blocked_report'
    || item.kind === 'decision_report'
    || item.kind === 'delivery_report'
  ) {
    const canReply = item.kind !== 'delivery_report' && Boolean(item.source.conversationId);
    return html`
      <div class="ac-actions">
        <button
          type="button"
          class="ac-btn ${item.kind === 'delivery_report' ? 'ac-btn--primary' : ''}"
          data-attention-action="mark-read"
          ?disabled=${busy}
          @click=${() => actions.onMarkRead(item)}
        >${translate('attention.action.markRead')}</button>
        ${canReply
          ? html`<button
              type="button"
              class="ac-btn"
              data-attention-action="toggle-reply"
              aria-expanded=${replyOpen ? 'true' : 'false'}
              ?disabled=${busy}
              @click=${() => actions.onToggleReplyBox(item.id)}
            >${translate('attention.action.replyLead')}</button>`
          : nothing}
      </div>
      ${replyOpen
        ? renderReplyComposer(
            item,
            draft,
            busy,
            actions,
            translate('attention.placeholder.directive'),
            translate('attention.action.send'),
            () => actions.onSendReply(item),
          )
        : nothing}
    `;
  }

  if (item.kind === 'owner_attention_record') {
    return html`
      <div class="ac-actions">
        <button
          type="button"
          class="ac-btn ac-btn--primary"
          data-attention-action="acknowledge"
          ?disabled=${busy}
          @click=${() => actions.onAcknowledge(item)}
        >${translate('attention.action.acknowledge')}</button>
      </div>
    `;
  }

  return html``;
}

function renderCard(
  item: AttentionItem,
  props: AttentionCenterViewProps,
): TemplateResult {
  const { state, actions, now, t: translate, canLocatePerson } = props;
  const focused = state.focusedItemId === item.id;
  const busy = state.busyItemIds.has(item.id);
  const itemError = state.itemErrors.get(item.id);
  const age = relativeTime(item.createdAt, now, translate);
  const canOpenConv = Boolean(item.source.conversationId && actions.onOpenConversation);
  const canLocate = Boolean(canLocatePerson && item.source.conversationId && actions.onLocatePerson);

  return html`
    <article
      class="ac-card"
      data-attention-id=${item.id}
      data-tier=${item.tier}
      data-kind=${item.kind}
      data-focused=${focused ? 'true' : 'false'}
      aria-busy=${busy ? 'true' : 'false'}
    >
      <header class="ac-card-head">
        <div class="ac-card-badges">
          <span class="ac-tier-pill" data-tier=${item.tier}>${translate(tierLabelKey(item.tier))}</span>
          <span class="ac-kind-tag">${translate(kindLabelKey(item.kind))}</span>
          ${item.source.scopeLabel
            ? html`<span class="ac-scope-tag">${item.source.scopeLabel}</span>`
            : nothing}
        </div>
        ${age ? html`<time class="ac-card-time">${age}</time>` : nothing}
      </header>
      <h3 class="ac-card-title">${item.headline || item.source.taskTitle || translate(kindLabelKey(item.kind))}</h3>
      ${renderCardBody(item, state, actions, translate)}
      ${itemError
        ? html`<p class="ac-card-error" role="alert">${itemError}</p>`
        : nothing}
      ${canOpenConv || canLocate
        ? html`<footer class="ac-card-foot">
            ${canOpenConv
              ? html`<button
                  type="button"
                  class="ac-link-btn"
                  data-attention-action="open-conversation"
                  @click=${() => actions.onOpenConversation?.(item)}
                >${translate('attention.action.openConversation')}</button>`
              : nothing}
            ${canLocate
              ? html`<button
                  type="button"
                  class="ac-link-btn"
                  data-attention-action="locate-person"
                  @click=${() => actions.onLocatePerson?.(item.source.conversationId!)}
                >${translate('attention.action.locatePerson')}</button>`
              : nothing}
          </footer>`
        : nothing}
    </article>
  `;
}

function renderTriageBulkBar(
  visibleItems: readonly AttentionItem[],
  state: AttentionCenterViewState,
  actions: AttentionCenterActions,
  translate: AttentionCenterViewProps['t'],
): TemplateResult | typeof nothing {
  if (state.tab !== 'action') return nothing;
  const openNonBlocking = visibleItems.filter(isTriageableQuestion);
  if (openNonBlocking.length === 0) return nothing;
  const questionIds = openNonBlocking
    .map((it) => it.source.guidanceId)
    .filter((id): id is string => Boolean(id));
  const convIds = new Set(openNonBlocking.map((it) => it.source.conversationId).filter(Boolean));
  const singleConvId = convIds.size === 1 ? [...convIds][0] : undefined;
  const busyConfirm = state.busyItemIds.has('op:bulk_confirm_default');
  const busyDismiss = state.busyItemIds.has('op:bulk_dismiss_questions');
  const busy = busyConfirm || busyDismiss;
  const bulkError = state.itemErrors.get('op:bulk_confirm_default') || state.itemErrors.get('op:bulk_dismiss_questions');

  return html`
    <div class="ac-triage-bar" data-part="triage-bar" role="region">
      <span class="ac-triage-summary">${translate('attention.triage.summary', { count: questionIds.length })}</span>
      <div class="ac-triage-actions">
        <button
          type="button"
          class="ac-btn ac-btn--primary"
          data-attention-action="bulk-confirm-default"
          ?disabled=${busy}
          @click=${() => actions.onBulkConfirmDefault(questionIds, singleConvId)}
        >${translate('attention.action.bulkConfirmDefault')}</button>
        <button
          type="button"
          class="ac-btn ac-btn--danger"
          data-attention-action="bulk-dismiss-questions"
          ?disabled=${busy}
          @click=${() => actions.onBulkDismissQuestions(questionIds, singleConvId)}
        >${translate('attention.action.bulkDismissQuestions')}</button>
      </div>
      ${bulkError ? html`<p class="ac-card-error" role="alert">${bulkError}</p>` : nothing}
    </div>
  `;
}

function renderLeadsTab(props: AttentionCenterViewProps): TemplateResult {
  const { operations, state, actions, canLocatePerson, t: translate } = props;
  const leads = operations.leads;
  if (leads.length === 0) {
    return html`
      <div class="ac-empty" data-part="empty">
        <p class="ac-empty-title">${translate('attention.empty.leadsTitle')}</p>
        <p class="ac-empty-desc">${translate('attention.empty.leadsDesc')}</p>
      </div>
    `;
  }
  return html`
    <div class="ac-list" role="list" data-part="leads-matrix">
      ${leads.map((lead) => {
        const tone = leadPhaseTone(lead.phase);
        const clearKey = `op:clear_queue:${lead.conversationId}`;
        const reviveKey = `op:lead:${lead.conversationId}`;
        const syncKey = `op:sync:${(lead.projectPath || '').replace(/[/\\]+$/, '')}`;
        const busy = state.busyItemIds.has(clearKey)
          || state.busyItemIds.has(reviveKey)
          || state.busyItemIds.has(syncKey);
        const leadError = state.itemErrors.get(clearKey)
          || state.itemErrors.get(reviveKey)
          || state.itemErrors.get(syncKey);
        const canClearQueue = lead.availableActions.includes('clear_pending_queue') || lead.queueDepth > 0;
        const canRevive = lead.availableActions.includes('revive_lead')
          || lead.phase === 'goal_gap_ready'
          || lead.phase === 'stalled_fault';
        const canSync = Boolean(lead.projectPath)
          && (lead.availableActions.includes('sync_integration_branch')
            || lead.integrationAhead > 0
            || lead.dirtyCheckout);
        const projectName = shortProjectName(lead.projectPath);

        return html`
          <article
            class="ac-card ac-ops-card"
            data-lead-id=${lead.conversationId}
            data-phase=${lead.phase}
            data-phase-tone=${tone}
            aria-busy=${busy ? 'true' : 'false'}
          >
            <header class="ac-card-head">
              <div class="ac-card-badges">
                <span class="ac-phase-pill" data-tone=${tone}>${translate(leadPhaseLabelKey(lead.phase))}</span>
                <span class="ac-kind-tag">${translate(roleLabelKey(lead.role))}</span>
                ${projectName ? html`<span class="ac-scope-tag">${projectName}</span>` : nothing}
              </div>
            </header>
            <h3 class="ac-card-title">${lead.title || projectName || lead.conversationId}</h3>
            ${lead.phaseReason ? html`<p class="ac-card-context">${lead.phaseReason}</p>` : nothing}
            <div class="ac-ops-metrics">
              <span class="ac-ops-metric" data-alert=${lead.queueDepth > 0 ? 'warn' : 'none'}>
                ${translate('attention.ops.queueDepth', { count: lead.queueDepth })}
              </span>
              ${lead.inboxUnreadCount > 0
                ? html`<span class="ac-ops-metric" data-alert="warn">
                    ${translate('attention.ops.inboxUnread', { count: lead.inboxUnreadCount })}
                  </span>`
                : nothing}
              <span class="ac-ops-metric" data-alert=${lead.activeWorkers > 0 ? 'accent' : 'none'}>
                ${translate('attention.ops.activeWorkers', { count: lead.activeWorkers })}
              </span>
              ${lead.failedWorkers > 0
                ? html`<span class="ac-ops-metric" data-alert="danger">
                    ${translate('attention.ops.failedWorkers', { count: lead.failedWorkers })}
                  </span>`
                : nothing}
              ${lead.openQuestions > 0
                ? html`<span class="ac-ops-metric" data-alert="warn">
                    ${translate('attention.ops.openQuestions', { count: lead.openQuestions })}
                  </span>`
                : nothing}
              ${lead.integrationAhead > 0
                ? html`<span class="ac-ops-metric" data-alert="accent">
                    ${translate('attention.ops.integrationAhead', { count: lead.integrationAhead })}
                  </span>`
                : nothing}
              ${lead.dirtyCheckout
                ? html`<span class="ac-ops-metric" data-alert="danger">
                    ${translate('attention.ops.dirtyCheckout')}
                  </span>`
                : nothing}
            </div>
            ${renderBreakdownPills(lead.queueBreakdown)}
            ${canClearQueue || canRevive || canSync
              ? html`<div class="ac-actions">
                  ${canClearQueue
                    ? html`<button
                        type="button"
                        class="ac-btn ac-btn--danger"
                        data-attention-action="lead-clear-queue"
                        ?disabled=${busy}
                        @click=${() => actions.onClearPendingQueue(lead.conversationId)}
                      >${translate('attention.action.clearPendingQueue')}</button>`
                    : nothing}
                  ${canRevive
                    ? html`<button
                        type="button"
                        class="ac-btn ac-btn--primary"
                        data-attention-action="lead-revive"
                        ?disabled=${busy}
                        @click=${() => actions.onReviveLead(lead)}
                      >${translate('attention.action.reviveLead')}</button>`
                    : nothing}
                  ${canSync
                    ? html`<button
                        type="button"
                        class="ac-btn"
                        data-attention-action="lead-sync-integration"
                        ?disabled=${busy}
                        @click=${() => actions.onSyncIntegrationBranch(lead.projectPath, syncKey)}
                      >${translate('attention.action.syncIntegration')}</button>`
                    : nothing}
                </div>`
              : nothing}
            ${leadError ? html`<p class="ac-card-error" role="alert">${leadError}</p>` : nothing}
            <footer class="ac-card-foot">
              ${actions.onOpenOpsConversation
                ? html`<button
                    type="button"
                    class="ac-link-btn"
                    data-attention-action="open-lead-conversation"
                    @click=${() => actions.onOpenOpsConversation?.(lead.conversationId, {
                      title: lead.title || projectName,
                      projectPath: lead.projectPath,
                    })}
                  >${translate('attention.action.openConversation')}</button>`
                : nothing}
              ${canLocatePerson && actions.onLocatePerson
                ? html`<button
                    type="button"
                    class="ac-link-btn"
                    data-attention-action="locate-person"
                    @click=${() => actions.onLocatePerson?.(lead.conversationId)}
                  >${translate('attention.action.locatePerson')}</button>`
                : nothing}
            </footer>
          </article>
        `;
      })}
    </div>
  `;
}

function renderFailuresTab(props: AttentionCenterViewProps): TemplateResult {
  const { operations, state, actions, now, canLocatePerson, t: translate } = props;
  const failures = operations.workerFailures;
  if (failures.length === 0) {
    return html`
      <div class="ac-empty" data-part="empty">
        <p class="ac-empty-title">${translate('attention.empty.failuresTitle')}</p>
        <p class="ac-empty-desc">${translate('attention.empty.failuresDesc')}</p>
      </div>
    `;
  }
  const clusters = new Map<string, AttentionWorkerFailure[]>();
  for (const item of failures) {
    const key = item.errorClass || 'unknown';
    const list = clusters.get(key);
    if (list) list.push(item);
    else clusters.set(key, [item]);
  }
  const sortedClusters = [...clusters.entries()].sort(
    (a, b) => b[1].length - a[1].length || a[0].localeCompare(b[0]),
  );

  return html`
    <div class="ac-list" data-part="worker-failure-radar">
      ${sortedClusters.map(([errorClass, members]) => html`
        <section class="ac-cluster" data-error-class=${errorClass}>
          <header class="ac-cluster-head">
            <code class="ac-cluster-class">${errorClass}</code>
            <span class="ac-cluster-count">${translate('attention.failure.clusterCount', { count: members.length })}</span>
          </header>
          <div class="ac-cluster-items">
            ${members.map((failure) => {
              const busyKey = `op:worker:${failure.assignmentId}`;
              const busy = state.busyItemIds.has(busyKey);
              const itemError = state.itemErrors.get(busyKey);
              const projectName = shortProjectName(failure.projectPath);
              const age = relativeTime(failure.updatedAtMs, now, translate);

              return html`
                <article
                  class="ac-card ac-ops-card ac-ops-card--danger"
                  data-assignment-id=${failure.assignmentId}
                  data-worker-status=${failure.status}
                  aria-busy=${busy ? 'true' : 'false'}
                >
                  <header class="ac-card-head">
                    <div class="ac-card-badges">
                      <span class="ac-phase-pill" data-tone="danger">
                        ${translate(failureStatusLabelKey(failure.status))}
                      </span>
                      ${projectName ? html`<span class="ac-scope-tag">${projectName}</span>` : nothing}
                    </div>
                    ${age ? html`<time class="ac-card-time">${age}</time>` : nothing}
                  </header>
                  <h3 class="ac-card-title">${failure.title}</h3>
                  ${failure.errorSummary
                    ? html`<p class="ac-card-warning">${failure.errorSummary}</p>`
                    : nothing}
                  <div class="ac-actions">
                    <button
                      type="button"
                      class="ac-btn ac-btn--primary"
                      data-attention-action="retry-failed-worker"
                      ?disabled=${busy}
                      @click=${() => actions.onRetryFailedWorker(failure)}
                    >${translate('attention.action.retryWorker')}</button>
                    <button
                      type="button"
                      class="ac-btn"
                      data-attention-action="archive-failed-worker"
                      ?disabled=${busy}
                      @click=${() => actions.onArchiveFailedWorker(failure)}
                    >${translate('attention.action.archiveWorker')}</button>
                  </div>
                  ${itemError ? html`<p class="ac-card-error" role="alert">${itemError}</p>` : nothing}
                  ${failure.workerConversationId
                    ? html`<footer class="ac-card-foot">
                        ${actions.onOpenOpsConversation
                          ? html`<button
                              type="button"
                              class="ac-link-btn"
                              data-attention-action="open-worker-conversation"
                              @click=${() => actions.onOpenOpsConversation?.(failure.workerConversationId, {
                                title: failure.title,
                                projectPath: failure.projectPath,
                              })}
                            >${translate('attention.action.openConversation')}</button>`
                          : nothing}
                        ${canLocatePerson && actions.onLocatePerson
                          ? html`<button
                              type="button"
                              class="ac-link-btn"
                              data-attention-action="locate-person"
                              @click=${() => actions.onLocatePerson?.(failure.workerConversationId)}
                            >${translate('attention.action.locatePerson')}</button>`
                          : nothing}
                      </footer>`
                    : nothing}
                </article>
              `;
            })}
          </div>
        </section>
      `)}
    </div>
  `;
}

function renderQueuesTab(props: AttentionCenterViewProps): TemplateResult {
  const { operations, state, actions, t: translate } = props;
  const backlogs = operations.queueBacklogs.filter(
    (item) => item.queueDepth > 0 || item.inboxUnreadCount > 0,
  );
  if (backlogs.length === 0) {
    return html`
      <div class="ac-empty" data-part="empty">
        <p class="ac-empty-title">${translate('attention.empty.queuesTitle')}</p>
        <p class="ac-empty-desc">${translate('attention.empty.queuesDesc')}</p>
      </div>
    `;
  }
  return html`
    <div class="ac-list" role="list" data-part="queue-backlogs">
      ${backlogs.map((entry) => {
        const busyKey = `op:clear_queue:${entry.conversationId}`;
        const busy = state.busyItemIds.has(busyKey);
        const itemError = state.itemErrors.get(busyKey);
        const headTone = entry.headStatus === 'blocked_gate'
          ? 'danger'
          : entry.headStatus === 'running'
            ? 'good'
            : entry.headStatus === 'leased'
              ? 'accent'
              : 'muted';

        return html`
          <article
            class="ac-card ac-ops-card"
            data-backlog-conv=${entry.conversationId}
            data-head-status=${entry.headStatus}
            aria-busy=${busy ? 'true' : 'false'}
          >
            <header class="ac-card-head">
              <div class="ac-card-badges">
                <span class="ac-phase-pill" data-tone=${headTone}>
                  ${translate(queueHeadLabelKey(entry.headStatus))}
                </span>
                <span class="ac-kind-tag">${translate(roleLabelKey(entry.role))}</span>
              </div>
              <div class="ac-ops-metrics">
                <span class="ac-ops-metric" data-alert=${entry.queueDepth > 0 ? 'warn' : 'none'}>
                  ${translate('attention.ops.queueDepth', { count: entry.queueDepth })}
                </span>
                ${entry.inboxUnreadCount > 0
                  ? html`<span class="ac-ops-metric" data-alert="warn">
                      ${translate('attention.ops.inboxUnread', { count: entry.inboxUnreadCount })}
                    </span>`
                  : nothing}
              </div>
            </header>
            <h3 class="ac-card-title">${entry.title}</h3>
            ${renderBreakdownPills(entry.breakdown)}
            <div class="ac-actions">
              <button
                type="button"
                class="ac-btn ac-btn--danger"
                data-attention-action="clear-pending-queue"
                ?disabled=${busy || entry.queueDepth === 0}
                @click=${() => actions.onClearPendingQueue(entry.conversationId)}
              >${translate('attention.action.clearPendingQueue')}</button>
            </div>
            ${itemError ? html`<p class="ac-card-error" role="alert">${itemError}</p>` : nothing}
            ${actions.onOpenOpsConversation
              ? html`<footer class="ac-card-foot">
                  <button
                    type="button"
                    class="ac-link-btn"
                    data-attention-action="open-backlog-conversation"
                    @click=${() => actions.onOpenOpsConversation?.(entry.conversationId, {
                      title: entry.title,
                    })}
                  >${translate('attention.action.openConversation')}</button>
                </footer>`
              : nothing}
          </article>
        `;
      })}
    </div>
  `;
}

export function renderAttentionCenterView(props: AttentionCenterViewProps): TemplateResult {
  const { variant, status, error, items, counts, operations, state, actions, t: translate } = props;
  const isItemTab = state.tab === 'action' || state.tab === 'updates';
  const tabItems = isItemTab ? items.filter((item) => tabForTier(item.tier) === state.tab) : [];

  const scopes = new Map<string, { label: string; count: number }>();
  for (const item of tabItems) {
    const key = scopeKeyOf(item);
    const existing = scopes.get(key);
    if (existing) existing.count += 1;
    else scopes.set(key, { label: item.source.scopeLabel || item.source.scope, count: 1 });
  }
  const activeFilter = state.scopeFilter !== 'all' && scopes.has(state.scopeFilter)
    ? state.scopeFilter
    : 'all';
  const visibleItems = activeFilter === 'all'
    ? tabItems
    : tabItems.filter((item) => scopeKeyOf(item) === activeFilter);

  const leadsAlertCount = operations.leads.filter((lead) => lead.phase !== 'idle_clean').length;
  const leadsUrgent = operations.leads.some(
    (lead) => URGENT_LEAD_PHASES.has(lead.phase) || lead.failedWorkers > 0,
  );
  const failuresCount = operations.workerFailures.length;
  const backlogsCount = operations.queueBacklogs.filter(
    (b) => b.queueDepth > 0 || b.inboxUnreadCount > 0,
  ).length;
  const backlogsUrgent = operations.queueBacklogs.some(
    (b) => b.headStatus === 'blocked_gate' || b.queueDepth > 3,
  );

  const hasAnyData = items.length > 0
    || operations.leads.length > 0
    || operations.workerFailures.length > 0
    || operations.queueBacklogs.length > 0;

  return html`
    <div class="ac-shell" data-variant=${variant}>
      ${variant === 'drawer'
        ? html`
            <header class="ac-header" data-part="header">
              <div class="ac-header-titles">
                <h2 class="ac-title">${translate('attention.title')}</h2>
                <span class="ac-subtitle">${translate('attention.subtitle')}</span>
              </div>
              <div class="ac-header-actions">
                <button
                  type="button"
                  class="ac-icon-btn"
                  data-attention-action="refresh"
                  title=${translate('attention.refresh')}
                  aria-label=${translate('attention.refresh')}
                  @click=${actions.onRefresh}
                >↻</button>
                ${actions.onClose
                  ? html`<button
                      type="button"
                      class="ac-icon-btn"
                      data-attention-action="close"
                      title=${translate('attention.close')}
                      aria-label=${translate('attention.close')}
                      @click=${actions.onClose}
                    >✕</button>`
                  : nothing}
              </div>
            </header>
          `
        : nothing}

      <div class="ac-tabs" role="tablist" data-part="tabs">
        <button
          type="button"
          class="ac-tab"
          role="tab"
          data-attention-tab="action"
          aria-selected=${state.tab === 'action' ? 'true' : 'false'}
          @click=${() => actions.onSelectTab('action')}
        >
          <span>${translate('attention.tab.actionRequired')}</span>
          ${counts.actionRequired > 0
            ? html`<span class="ac-tab-count" data-urgent=${counts.blockingGate > 0 ? 'true' : 'false'}>${counts.actionRequired}</span>`
            : nothing}
        </button>
        <button
          type="button"
          class="ac-tab"
          role="tab"
          data-attention-tab="leads"
          aria-selected=${state.tab === 'leads' ? 'true' : 'false'}
          @click=${() => actions.onSelectTab('leads')}
        >
          <span>${translate('attention.tab.leads')}</span>
          ${operations.leads.length > 0
            ? html`<span class="ac-tab-count" data-urgent=${leadsUrgent ? 'true' : 'false'}>${leadsAlertCount || operations.leads.length}</span>`
            : nothing}
        </button>
        <button
          type="button"
          class="ac-tab"
          role="tab"
          data-attention-tab="failures"
          aria-selected=${state.tab === 'failures' ? 'true' : 'false'}
          @click=${() => actions.onSelectTab('failures')}
        >
          <span>${translate('attention.tab.failures')}</span>
          ${failuresCount > 0
            ? html`<span class="ac-tab-count" data-urgent="true">${failuresCount}</span>`
            : nothing}
        </button>
        <button
          type="button"
          class="ac-tab"
          role="tab"
          data-attention-tab="queues"
          aria-selected=${state.tab === 'queues' ? 'true' : 'false'}
          @click=${() => actions.onSelectTab('queues')}
        >
          <span>${translate('attention.tab.queues')}</span>
          ${backlogsCount > 0
            ? html`<span class="ac-tab-count" data-urgent=${backlogsUrgent ? 'true' : 'false'}>${backlogsCount}</span>`
            : nothing}
        </button>
        <button
          type="button"
          class="ac-tab"
          role="tab"
          data-attention-tab="updates"
          aria-selected=${state.tab === 'updates' ? 'true' : 'false'}
          @click=${() => actions.onSelectTab('updates')}
        >
          <span>${translate('attention.tab.updates')}</span>
          ${counts.updates > 0
            ? html`<span class="ac-tab-count">${counts.updates}</span>`
            : nothing}
        </button>
        ${variant === 'embedded'
          ? html`<button
              type="button"
              class="ac-icon-btn ac-tab-refresh"
              data-attention-action="refresh"
              title=${translate('attention.refresh')}
              aria-label=${translate('attention.refresh')}
              @click=${actions.onRefresh}
            >↻</button>`
          : nothing}
      </div>

      ${isItemTab && scopes.size > 1
        ? html`
            <div class="ac-filters" data-part="filters">
              <button
                type="button"
                class="ac-filter-chip"
                data-active=${activeFilter === 'all' ? 'true' : 'false'}
                @click=${() => actions.onSelectScope('all')}
              >${translate('attention.filter.all')} (${tabItems.length})</button>
              ${Array.from(scopes.entries()).map(
                ([key, info]) => html`
                  <button
                    type="button"
                    class="ac-filter-chip"
                    data-active=${activeFilter === key ? 'true' : 'false'}
                    @click=${() => actions.onSelectScope(key)}
                  >${info.label} (${info.count})</button>
                `,
              )}
            </div>
          `
        : nothing}

      <div class="ac-body" data-part="body">
        ${status === 'loading' && !hasAnyData
          ? html`<div class="ac-empty" role="status">${translate('common.loading')}</div>`
          : error && !hasAnyData
            ? html`
                <div class="ac-empty ac-empty--error" role="alert">
                  <p>${translate('attention.loadError')}</p>
                  <button type="button" class="ac-btn" @click=${actions.onRefresh}>
                    ${translate('attention.retry')}
                  </button>
                </div>
              `
            : state.tab === 'leads'
              ? renderLeadsTab(props)
              : state.tab === 'failures'
                ? renderFailuresTab(props)
                : state.tab === 'queues'
                  ? renderQueuesTab(props)
                  : html`
                      ${renderTriageBulkBar(visibleItems, state, actions, translate)}
                      ${visibleItems.length === 0
                        ? html`
                            <div class="ac-empty" data-part="empty">
                              <p class="ac-empty-title">
                                ${translate(state.tab === 'action' ? 'attention.empty.actionTitle' : 'attention.empty.updatesTitle')}
                              </p>
                              <p class="ac-empty-desc">
                                ${translate(state.tab === 'action' ? 'attention.empty.actionDesc' : 'attention.empty.updatesDesc')}
                              </p>
                            </div>
                          `
                        : html`
                            <div class="ac-list" role="list">
                              ${visibleItems.map((item) => renderCard(item, props))}
                            </div>
                          `}
                    `}
      </div>
    </div>
  `;
}
