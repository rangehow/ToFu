/**
 * Single typed Turn-intent dispatch boundary for all Studio, Cinema, Slides,
 * Paper, Media, Browser Site Pack, and Device/Resource actions.
 *
 * Replaces DOM `#userInput` prompt hijacking and hardcoded internal tool names
 * with strongly-typed Conversation Sync v3 `CreateTurnRequest.turnIntent`
 * payloads resolved authoritatively on the Rust backend
 * (`packages/tofu-core-utils/src/turn_intent.rs`).
 */
import {
  conversationSyncApi,
  type CreateTurnRequest,
  type TurnIntentPayload,
} from '../../api/conversation-sync.generated';
import { createTurnCommandId } from '../../core/turn-command';
import { featureRegistry } from '../../feature-registry';
import { t } from '../../i18n';
import { iconHtml } from '../../icons';

export type TurnIntentName =
  | 'browser.site_pack.capture'
  | 'cinema.action'
  | 'cinema.mux_av'
  | 'cinema.quote.approve'
  | 'cinema.quote.cheaper'
  | 'cinema.retime_clip'
  | 'cinema.starter'
  | 'cinema.taste.submit'
  | 'deliverables.start'
  | 'devices.colab.use'
  | 'devices.gdrive.use'
  | 'devices.resource.use'
  | 'paper.chat.ask'
  | 'paper.source.action'
  | 'slides.from_media'
  | 'slides.from_plan'
  | 'slides.from_report'
  | 'slides.rewrite_page'
  | 'slides.to_video'
  | 'video.from_media';

export interface TypedTurnIntent {
  readonly intent: TurnIntentName;
  readonly params?: Record<string, unknown>;
  readonly displayLabel?: string;
}

export interface SubmitTurnIntentInput extends TypedTurnIntent {
  readonly userText?: string;
  readonly injectMode?: 'steer' | 'queue';
  readonly config?: Record<string, unknown>;
}

export interface SubmitTurnIntentPorts {
  readonly getConversation?: (convId: string) => Record<string, unknown> | null;
  readonly submitConversation?: (
    conversation: Record<string, unknown>,
    message: unknown,
    config: Record<string, unknown>,
    extra: Record<string, unknown>,
  ) => Promise<Record<string, unknown>>;
  readonly createTurn?: (
    conversationId: string,
    payload: CreateTurnRequest,
  ) => Promise<Record<string, unknown>>;
  readonly getDefaultConfig?: () => Record<string, unknown>;
  readonly commandId?: string;
}

export interface PendingComposerIntent extends TypedTurnIntent {
  readonly badgeLabel: string;
}

type RuntimeIntentBridge = {
  ConversationTurnStore?: {
    submitConversation?: (
      conversation: Record<string, unknown>,
      message: unknown,
      config: Record<string, unknown>,
      extra: Record<string, unknown>,
    ) => Promise<Record<string, unknown>>;
  };
  conversations?: Array<Record<string, unknown>>;
  currentConvId?: string;
  newConversation?: () => Record<string, unknown> | string | void;
  buildActiveTurnConfig?: () => Record<string, unknown>;
  _buildSendConfig?: () => Record<string, unknown>;
  showToast?: (message: string, variant?: string) => void;
};

const INTENT_SYNTAX_RE = /^[a-z][a-z0-9._-]{0,127}$/;

let pendingComposerIntent: PendingComposerIntent | null = null;
const pendingIntentListeners = new Set<(intent: PendingComposerIntent | null) => void>();

function runtimeBridge(): RuntimeIntentBridge {
  return featureRegistry as unknown as RuntimeIntentBridge;
}

export function normalizeTurnIntentPayload(input: TypedTurnIntent): TurnIntentPayload {
  const intent = String(input?.intent || '').trim();
  if (!INTENT_SYNTAX_RE.test(intent)) {
    throw new Error(`Invalid turn intent identifier: ${intent}`);
  }
  const payload: TurnIntentPayload = { intent };
  if (input.params && typeof input.params === 'object' && !Array.isArray(input.params)) {
    const cleanParams: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(input.params)) {
      if (v !== undefined) cleanParams[k] = v;
    }
    if (Object.keys(cleanParams).length > 0) {
      payload.params = cleanParams;
    }
  }
  const displayLabel = typeof input.displayLabel === 'string' ? input.displayLabel.trim() : '';
  if (displayLabel) {
    payload.displayLabel = displayLabel.slice(0, 500);
  }
  return payload;
}

function resolveRuntimeConversation(convId: string): Record<string, unknown> | null {
  const bridge = runtimeBridge();
  const list = Array.isArray(bridge.conversations) ? bridge.conversations : [];
  const found = list.find((c) => c && typeof c === 'object' && String(c.id || '') === convId);
  if (found) return found;
  return convId ? { id: convId, _localOnly: false } : null;
}

function resolveDefaultConfig(): Record<string, unknown> {
  const bridge = runtimeBridge();
  if (typeof bridge.buildActiveTurnConfig === 'function') {
    try {
      const cfg = bridge.buildActiveTurnConfig();
      if (cfg && typeof cfg === 'object') return cfg;
    } catch { /* fall through */ }
  }
  if (typeof bridge._buildSendConfig === 'function') {
    try {
      const cfg = bridge._buildSendConfig();
      if (cfg && typeof cfg === 'object') return cfg;
    } catch { /* fall through */ }
  }
  return {};
}

export function resolveActiveConversationId(): string {
  const bridge = runtimeBridge();
  const existing = typeof bridge.currentConvId === 'string' ? bridge.currentConvId.trim() : '';
  if (existing) return existing;
  if (typeof bridge.newConversation === 'function') {
    const created = bridge.newConversation();
    if (typeof created === 'string' && created.trim()) return created.trim();
    if (created && typeof created === 'object' && typeof created.id === 'string') {
      return created.id.trim();
    }
    const after = typeof bridge.currentConvId === 'string' ? bridge.currentConvId.trim() : '';
    if (after) return after;
  }
  return '';
}

/**
 * Dispatch a strongly-typed Turn intent directly over Conversation Sync v3
 * (`createTurn`) without touching `#userInput` or assembling prompt walls.
 */
export async function submitTurnIntent(
  convId: string,
  input: SubmitTurnIntentInput,
  ports: SubmitTurnIntentPorts = {},
): Promise<Record<string, unknown>> {
  const targetConvId = String(convId || '').trim() || resolveActiveConversationId();
  if (!targetConvId) {
    throw new Error('Cannot submit turn intent without an active conversation.');
  }
  const turnIntent = normalizeTurnIntentPayload(input);
  const commandId = ports.commandId || createTurnCommandId();
  const config = {
    ...(ports.getDefaultConfig ? ports.getDefaultConfig() : resolveDefaultConfig()),
    ...(input.config || {}),
  };
  const userText = typeof input.userText === 'string' ? input.userText.trim() : '';
  const message = userText ? { text: userText } : undefined;
  const extra: Record<string, unknown> = {
    commandId,
    turnIntent,
    ...(input.injectMode ? { injectMode: input.injectMode } : {}),
  };

  const bridge = runtimeBridge();
  const submitConversation = ports.submitConversation
    ?? bridge.ConversationTurnStore?.submitConversation?.bind(bridge.ConversationTurnStore);
  const conversation = ports.getConversation
    ? ports.getConversation(targetConvId)
    : resolveRuntimeConversation(targetConvId);

  if (submitConversation && conversation) {
    return submitConversation(conversation, message, config, extra);
  }

  const createTurn = ports.createTurn
    ?? ((id: string, payload: CreateTurnRequest) =>
      conversationSyncApi.createTurn(id, payload) as Promise<Record<string, unknown>>);

  const requestPayload: CreateTurnRequest = {
    commandId,
    config,
    turnIntent,
    ...(message ? { message } : {}),
    ...(input.injectMode ? { injectMode: input.injectMode } : {}),
    conversation: { allowCreate: true },
  };
  return createTurn(targetConvId, requestPayload);
}

function intentIconName(intent: TurnIntentName): string {
  if (intent.startsWith('browser.')) return 'globe';
  if (intent === 'devices.colab.use') return 'zap';
  if (intent === 'devices.gdrive.use') return 'folder';
  if (intent.startsWith('devices.')) return 'monitor';
  if (intent.startsWith('cinema.') || intent.startsWith('video.')) return 'film';
  if (intent.startsWith('slides.')) return 'slides';
  if (intent.startsWith('paper.')) return 'file';
  return 'sparkles';
}

function splitIntentBadgeLabel(badgeLabel: string): { prefix: string; sep: string; value: string } | null {
  const match = /^([^:：]{1,80})([:：]\s*)(.+)$/.exec(badgeLabel);
  if (!match) return null;
  const prefix = match[1]!.trim();
  const value = match[3]!.trim();
  if (!prefix || !value) return null;
  return { prefix, sep: match[2]!, value };
}

function buildIntentTooltip(pending: PendingComposerIntent): string {
  const rawDomains = pending.params?.domains;
  if (Array.isArray(rawDomains)) {
    const domains = rawDomains
      .filter((entry): entry is string => typeof entry === 'string')
      .map((entry) => entry.trim())
      .filter(Boolean);
    if (domains.length > 0) {
      return `${pending.badgeLabel} · ${domains.join(', ')}`;
    }
  }
  return pending.badgeLabel;
}

function createIconSlot(doc: Document, className: string, name: string, size: number): HTMLSpanElement {
  const slot = doc.createElement('span');
  if (className) slot.className = className;
  slot.setAttribute('aria-hidden', 'true');
  slot.innerHTML = iconHtml(name, size, 'display:block;vertical-align:0');
  return slot;
}

function resolveIntentChipAnchor(host: Element, input: HTMLElement | null): ChildNode | null {
  const inputRow = input?.closest('.input-row');
  if (inputRow && inputRow.parentElement === host) return inputRow;
  if (input && input.parentElement === host) return input;
  return host.firstChild;
}

function renderComposerIntentChip(doc: Document, pending: PendingComposerIntent | null): void {
  const existing = doc.getElementById('composerTurnIntentChip');
  if (!pending) {
    existing?.remove();
    return;
  }
  const input = doc.getElementById('userInput');
  const host = input?.closest('.input-box') || input?.parentElement;
  if (!host) return;
  const anchor = resolveIntentChipAnchor(host, input);
  let chip = existing;
  if (!chip) {
    chip = doc.createElement('div');
    chip.id = 'composerTurnIntentChip';
    chip.className = 'composer-intent-chip';
    chip.setAttribute('role', 'status');
    host.insertBefore(chip, anchor);
  } else if (chip.parentElement !== host) {
    host.insertBefore(chip, anchor);
  }
  chip.dataset.turnIntent = pending.intent;
  chip.title = buildIntentTooltip(pending);
  chip.replaceChildren();

  const icon = createIconSlot(doc, 'composer-intent-chip__icon', intentIconName(pending.intent), 14);
  const label = doc.createElement('span');
  label.className = 'composer-intent-chip__label';
  const parts = splitIntentBadgeLabel(pending.badgeLabel);
  if (parts) {
    const prefix = doc.createElement('span');
    prefix.className = 'composer-intent-chip__prefix';
    prefix.textContent = parts.prefix;
    const sep = doc.createElement('span');
    sep.className = 'composer-intent-chip__sep';
    sep.setAttribute('aria-hidden', 'true');
    sep.textContent = parts.sep;
    const value = doc.createElement('span');
    value.className = 'composer-intent-chip__value';
    value.textContent = parts.value;
    label.append(prefix, sep, value);
  } else {
    const value = doc.createElement('span');
    value.className = 'composer-intent-chip__value';
    value.textContent = pending.badgeLabel;
    label.append(value);
  }

  const translatedDismiss = t('common.remove');
  const dismissLabel = translatedDismiss && translatedDismiss !== 'common.remove'
    ? translatedDismiss
    : 'Dismiss attached intent';
  const dismiss = doc.createElement('button');
  dismiss.type = 'button';
  dismiss.className = 'composer-intent-chip__dismiss';
  dismiss.setAttribute('aria-label', dismissLabel);
  dismiss.title = dismissLabel;
  dismiss.append(createIconSlot(doc, '', 'x', 12));
  dismiss.addEventListener('click', () => clearPendingComposerIntent(doc));
  chip.append(icon, label, dismiss);
}

/**
 * Attach a typed intent to the main chat composer without mutating `#userInput`
 * with prompt walls or internal tool names. When the user submits their own
 * message, `consumePendingComposerIntent()` attaches `turnIntent` to the
 * outgoing `CreateTurnRequest`.
 */
export function attachPendingComposerIntent(
  intent: TypedTurnIntent,
  options: { doc?: Document; focusComposer?: boolean; placeholder?: string } = {},
): PendingComposerIntent {
  const normalized = normalizeTurnIntentPayload(intent);
  const badgeLabel = normalized.displayLabel || normalized.intent;
  pendingComposerIntent = {
    intent: normalized.intent as TurnIntentName,
    ...(normalized.params ? { params: normalized.params } : {}),
    ...(normalized.displayLabel ? { displayLabel: normalized.displayLabel } : {}),
    badgeLabel,
  };
  const doc = options.doc ?? (typeof document !== 'undefined' ? document : undefined);
  if (doc) {
    renderComposerIntentChip(doc, pendingComposerIntent);
    if (options.focusComposer !== false) {
      const input = doc.getElementById('userInput');
      if (input instanceof HTMLTextAreaElement) {
        if (options.placeholder && !input.value.trim()) {
          input.placeholder = options.placeholder;
        }
        input.focus();
      }
    }
  }
  for (const listener of [...pendingIntentListeners]) {
    listener(pendingComposerIntent);
  }
  return pendingComposerIntent;
}

export function peekPendingComposerIntent(): PendingComposerIntent | null {
  return pendingComposerIntent;
}

export function consumePendingComposerIntent(doc?: Document): TurnIntentPayload | null {
  if (!pendingComposerIntent) return null;
  const current = pendingComposerIntent;
  clearPendingComposerIntent(doc);
  return normalizeTurnIntentPayload(current);
}

export function clearPendingComposerIntent(doc?: Document): void {
  pendingComposerIntent = null;
  const targetDoc = doc ?? (typeof document !== 'undefined' ? document : undefined);
  if (targetDoc) {
    renderComposerIntentChip(targetDoc, null);
  }
  for (const listener of [...pendingIntentListeners]) {
    listener(null);
  }
}

export function subscribePendingComposerIntent(
  listener: (intent: PendingComposerIntent | null) => void,
): () => void {
  pendingIntentListeners.add(listener);
  return () => { pendingIntentListeners.delete(listener); };
}

Object.assign(featureRegistry, {
  submitTurnIntent,
  attachPendingComposerIntent,
  peekPendingComposerIntent,
  consumePendingComposerIntent,
  clearPendingComposerIntent,
});
