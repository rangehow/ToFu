/**
 * Non-destructive Clear Chat modal (`POST /api/v4/conversations/{id}/clear-session`).
 *
 * Fetches an authoritative `dryRun: true` preview so the owner sees exact live
 * counts of archived turns vs preserved background tasks, board items,
 * deliverables, and proactive questions before confirming.
 */
import { apiFailure } from '../api/errors';
import { request as transportRequest } from '../api/transport';
import { t } from '../i18n';
import { readLiveRuntimeBinding } from '../feature-registry';
import '../styles/application/43-session-clear.css';

export interface ClearSessionPreview {
  conversationId: string;
  dryRun: boolean;
  mode: 'handoff' | 'blank';
  epoch: number;
  floorOrdinal: number;
  archivedTurnCount: number;
  boundaryTurnId?: string;
  clearedQueueCount?: number;
  busy?: boolean;
  alreadyClear?: boolean;
  preserved: {
    openTasks: number;
    activeWorkers: number;
    openQuestions: number;
    deliverables: number;
    pendingQueue?: number;
  };
}

export interface ClearSessionModalPorts {
  conversationId: string;
  title?: string;
  clearSession?: (
    convId: string,
    payload: { mode: 'handoff' | 'blank'; prunePendingQueue?: boolean; dryRun?: boolean },
  ) => Promise<ClearSessionPreview>;
  onCleared?: (result: ClearSessionPreview) => Promise<void> | void;
}

let activeModalCleanup: (() => void) | null = null;

function createEl<K extends keyof HTMLElementTagNameMap>(
  doc: Document,
  tag: K,
  className?: string,
  text?: string,
): HTMLElementTagNameMap[K] {
  const el = doc.createElement(tag);
  if (className) el.className = className;
  if (text !== undefined) el.textContent = text;
  return el;
}

export async function openClearSessionModal(ports: ClearSessionModalPorts): Promise<void> {
  if (!ports.conversationId) return;
  activeModalCleanup?.();

  const doc = document;
  const invoke = ports.clearSession
    ?? (async (convId, payload) => {
      const api = readLiveRuntimeBinding('API') as {
        conversations?: {
          clearSession?: (
            id: string,
            body: { mode: 'handoff' | 'blank'; prunePendingQueue?: boolean; dryRun?: boolean },
          ) => Promise<ClearSessionPreview>;
        };
      } | undefined;
      if (api?.conversations?.clearSession) {
        return api.conversations.clearSession(convId, payload);
      }
      const idempotencyKey = typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function'
        ? crypto.randomUUID()
        : `sc_${Date.now()}_${Math.random().toString(36).slice(2, 10)}`;
      return transportRequest<ClearSessionPreview>(
        `/api/v4/conversations/${encodeURIComponent(convId)}/clear-session`,
        {
          method: 'POST',
          json: payload,
          ...(payload.dryRun ? {} : { headers: { 'Idempotency-Key': idempotencyKey } }),
          onError: 'throw',
        },
      );
    });

  const backdrop = createEl(doc, 'div', 'session-clear-backdrop');
  backdrop.dataset.sessionClearModal = 'true';

  const dialog = createEl(doc, 'div', 'session-clear-dialog');
  dialog.setAttribute('role', 'dialog');
  dialog.setAttribute('aria-modal', 'true');
  dialog.setAttribute('aria-labelledby', 'sessionClearDialogTitle');

  const header = createEl(doc, 'div', 'session-clear-header');
  const titleWrap = createEl(doc, 'div', 'session-clear-title-wrap');
  const titleEl = createEl(doc, 'h3', 'session-clear-title', t('sessionClear.modalTitle'));
  titleEl.id = 'sessionClearDialogTitle';
  const subtitleEl = createEl(
    doc,
    'p',
    'session-clear-subtitle',
    ports.title
      ? t('sessionClear.modalSubtitleNamed', { title: ports.title })
      : t('sessionClear.modalSubtitle'),
  );
  titleWrap.append(titleEl, subtitleEl);

  const closeBtn = createEl(doc, 'button', 'session-clear-close', '×');
  closeBtn.type = 'button';
  closeBtn.setAttribute('aria-label', t('common.close'));
  header.append(titleWrap, closeBtn);

  const body = createEl(doc, 'div', 'session-clear-body');
  const statusBanner = createEl(doc, 'div', 'session-clear-status');
  statusBanner.hidden = true;
  statusBanner.setAttribute('role', 'status');

  const loadingRow = createEl(doc, 'div', 'session-clear-loading', t('sessionClear.loadingPreview'));
  const summaryGrid = createEl(doc, 'div', 'session-clear-grid');
  summaryGrid.hidden = true;

  const modeGroup = createEl(doc, 'fieldset', 'session-clear-modes');
  modeGroup.hidden = true;
  const modeLegend = createEl(doc, 'legend', 'session-clear-legend', t('sessionClear.modeLegend'));
  modeGroup.appendChild(modeLegend);

  let selectedMode: 'handoff' | 'blank' = 'handoff';
  let prunePendingQueue = false;
  let submitting = false;
  let previewData: ClearSessionPreview | null = null;

  const makeModeOption = (
    value: 'handoff' | 'blank',
    labelText: string,
    descText: string,
    badgeText?: string,
  ): HTMLLabelElement => {
    const label = createEl(doc, 'label', 'session-clear-mode-option');
    label.dataset.mode = value;
    const radio = createEl(doc, 'input', 'session-clear-radio');
    radio.type = 'radio';
    radio.name = 'sessionClearMode';
    radio.value = value;
    radio.checked = value === selectedMode;
    radio.addEventListener('change', () => {
      if (radio.checked) {
        selectedMode = value;
        syncModeSelection();
      }
    });
    const textCol = createEl(doc, 'span', 'session-clear-mode-copy');
    const head = createEl(doc, 'span', 'session-clear-mode-head');
    head.appendChild(createEl(doc, 'span', 'session-clear-mode-label', labelText));
    if (badgeText) {
      head.appendChild(createEl(doc, 'span', 'session-clear-mode-badge', badgeText));
    }
    const desc = createEl(doc, 'span', 'session-clear-mode-desc', descText);
    textCol.append(head, desc);
    label.append(radio, textCol);
    return label;
  };

  const handoffOption = makeModeOption(
    'handoff',
    t('sessionClear.modeHandoffTitle'),
    t('sessionClear.modeHandoffDesc'),
    t('sessionClear.recommended'),
  );
  const blankOption = makeModeOption(
    'blank',
    t('sessionClear.modeBlankTitle'),
    t('sessionClear.modeBlankDesc'),
  );
  modeGroup.append(handoffOption, blankOption);

  const syncModeSelection = (): void => {
    handoffOption.classList.toggle('is-selected', selectedMode === 'handoff');
    blankOption.classList.toggle('is-selected', selectedMode === 'blank');
  };
  syncModeSelection();

  const queueOptWrap = createEl(doc, 'label', 'session-clear-queue-opt');
  queueOptWrap.hidden = true;
  const queueCheckbox = createEl(doc, 'input');
  queueCheckbox.type = 'checkbox';
  queueCheckbox.addEventListener('change', () => {
    prunePendingQueue = queueCheckbox.checked;
  });
  const queueLabelSpan = createEl(doc, 'span', 'session-clear-queue-label');
  queueOptWrap.append(queueCheckbox, queueLabelSpan);

  body.append(statusBanner, loadingRow, summaryGrid, modeGroup, queueOptWrap);

  const footer = createEl(doc, 'div', 'session-clear-footer');
  const cancelBtn = createEl(doc, 'button', 'session-clear-btn session-clear-btn--ghost', t('common.cancel'));
  cancelBtn.type = 'button';
  const confirmBtn = createEl(doc, 'button', 'session-clear-btn session-clear-btn--primary', t('sessionClear.confirmAction'));
  confirmBtn.type = 'button';
  confirmBtn.disabled = true;
  footer.append(cancelBtn, confirmBtn);

  dialog.append(header, body, footer);
  backdrop.appendChild(dialog);
  doc.body.appendChild(backdrop);

  let closed = false;
  const cleanup = (): void => {
    if (closed) return;
    closed = true;
    doc.removeEventListener('keydown', onKeydown);
    backdrop.remove();
    if (activeModalCleanup === cleanup) activeModalCleanup = null;
  };
  activeModalCleanup = cleanup;

  const onKeydown = (ev: KeyboardEvent): void => {
    if (ev.key === 'Escape' && !submitting) {
      ev.preventDefault();
      cleanup();
    }
  };
  doc.addEventListener('keydown', onKeydown);
  backdrop.addEventListener('click', (ev) => {
    if (ev.target === backdrop && !submitting) cleanup();
  });
  closeBtn.addEventListener('click', () => { if (!submitting) cleanup(); });
  cancelBtn.addEventListener('click', () => { if (!submitting) cleanup(); });

  const showBanner = (kind: 'error' | 'warn', message: string): void => {
    statusBanner.className = `session-clear-status session-clear-status--${kind}`;
    statusBanner.textContent = message;
    statusBanner.hidden = false;
  };

  const renderPreview = (preview: ClearSessionPreview): void => {
    previewData = preview;
    loadingRow.hidden = true;
    summaryGrid.hidden = false;
    modeGroup.hidden = false;
    summaryGrid.replaceChildren();

    const clearedCard = createEl(doc, 'div', 'session-clear-card session-clear-card--reset');
    clearedCard.appendChild(createEl(doc, 'div', 'session-clear-card-title', t('sessionClear.willClearTitle')));
    const clearedList = createEl(doc, 'ul', 'session-clear-card-list');
    clearedList.appendChild(createEl(
      doc,
      'li',
      undefined,
      t('sessionClear.willClearTurns', { n: preview.archivedTurnCount }),
    ));
    clearedList.appendChild(createEl(doc, 'li', undefined, t('sessionClear.willClearArchiveNote')));
    clearedCard.appendChild(clearedList);

    const keptCard = createEl(doc, 'div', 'session-clear-card session-clear-card--keep');
    keptCard.appendChild(createEl(doc, 'div', 'session-clear-card-title', t('sessionClear.willPreserveTitle')));
    const keptList = createEl(doc, 'ul', 'session-clear-card-list');
    const p = preview.preserved;
    const rows: string[] = [
      t('sessionClear.preserveWorkers', { n: p.activeWorkers }),
      t('sessionClear.preserveBoard', { n: p.openTasks }),
      t('sessionClear.preserveQuestions', { n: p.openQuestions }),
      t('sessionClear.preserveDeliverables', { n: p.deliverables }),
      t('sessionClear.preserveBindings'),
    ];
    for (const row of rows) {
      keptList.appendChild(createEl(doc, 'li', undefined, row));
    }
    keptCard.appendChild(keptList);

    summaryGrid.append(clearedCard, keptCard);

    const pendingQueue = p.pendingQueue ?? 0;
    if (pendingQueue > 0) {
      queueLabelSpan.textContent = t('sessionClear.pruneQueueLabel', { n: pendingQueue });
      queueOptWrap.hidden = false;
    } else {
      queueOptWrap.hidden = true;
    }

    if (preview.busy) {
      showBanner('warn', t('sessionClear.busyWarning'));
      confirmBtn.disabled = true;
    } else if (preview.alreadyClear && preview.archivedTurnCount === 0) {
      showBanner('warn', t('sessionClear.alreadyEmpty'));
      confirmBtn.disabled = true;
    } else {
      statusBanner.hidden = true;
      confirmBtn.disabled = false;
    }
  };

  confirmBtn.addEventListener('click', async () => {
    if (submitting || !previewData || previewData.busy) return;
    submitting = true;
    confirmBtn.disabled = true;
    cancelBtn.disabled = true;
    closeBtn.disabled = true;
    confirmBtn.textContent = t('sessionClear.clearingAction');
    statusBanner.hidden = true;
    try {
      const result = await invoke(ports.conversationId, {
        mode: selectedMode,
        prunePendingQueue,
        dryRun: false,
      });
      cleanup();
      if (ports.onCleared) {
        await ports.onCleared(result);
      } else {
        await refreshConversationAfterClear(ports.conversationId);
      }
    } catch (error) {
      submitting = false;
      cancelBtn.disabled = false;
      closeBtn.disabled = false;
      confirmBtn.disabled = false;
      confirmBtn.textContent = t('sessionClear.confirmAction');
      const failure = apiFailure(error);
      const msg = failure.code === 'conversation_busy'
        ? t('sessionClear.busyWarning')
        : failure.code === 'watchdog_conversation_protected'
          ? t('sessionClear.watchdogProtected')
          : failure.message || t('sessionClear.failed');
      showBanner('error', msg);
    }
  });

  try {
    const preview = await invoke(ports.conversationId, { mode: 'handoff', dryRun: true });
    if (closed) return;
    renderPreview(preview);
  } catch (error) {
    if (closed) return;
    loadingRow.hidden = true;
    const failure = apiFailure(error);
    const msg = failure.code === 'watchdog_conversation_protected'
      ? t('sessionClear.watchdogProtected')
      : failure.message || t('sessionClear.previewFailed');
    showBanner('error', msg);
  }
}

async function refreshConversationAfterClear(conversationId: string): Promise<void> {
  const store = readLiveRuntimeBinding('ConversationTurnStore') as {
    syncConversation?: (conv: unknown, opts?: Record<string, unknown>) => Promise<unknown>;
    refreshConversation?: (conv: unknown, opts?: Record<string, unknown>) => Promise<unknown>;
    wakeConversation?: (conv: unknown) => Promise<unknown>;
  } | undefined;
  const getConvById = readLiveRuntimeBinding('getConvById') as ((id: string) => unknown) | undefined;
  const conv = getConvById?.(conversationId);
  if (conv && store) {
    if (typeof store.refreshConversation === 'function') {
      await store.refreshConversation(conv, { force: true, reason: 'session_cleared' });
      return;
    }
    if (typeof store.syncConversation === 'function') {
      await store.syncConversation(conv, { force: true, reason: 'session_cleared' });
      return;
    }
    if (typeof store.wakeConversation === 'function') {
      await store.wakeConversation(conv);
    }
  }
}
