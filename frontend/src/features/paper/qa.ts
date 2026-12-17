import { featureRegistry } from '../../feature-registry';
import { activePaperHash, setActivePaperHash } from './report-preferences';
import { escapeHtml as escape } from '../../html-safety';
import type { I18nKey } from '../../i18n';
import type { PaperSaveScope } from './library';
import { createButton } from '../../ui/button';
import { moveRetainedNodeBefore } from '../../conversation/ui/rich-card-reconciliation';
import { decoratePaperEvidence, destroyPaperEvidence } from './evidence';
import { clearLitContainer, html, safeLitRender, unsafeHTML } from './lit-render';
import {
  applyPaperToolRoundEvent,
  ensurePaperHeadlessSession,
  paperSessionConversationId,
  reconcilePaperToolMarkup,
  type PaperToolRoundLike,
} from './headless-session';
import {
  observePaperTask,
  paperDetachPush,
  paperIngestEvent,
  taskReplayIngestPage,
  type PaperPushEvent,
  type PaperPushState,
} from './push-transport';
import {
  canonicalPaperHash,
  paperSourceRetryRequired,
} from './source-start';
import { finishPaperBatchProgress } from './tool-batch-progress';

type JsonObject = Record<string, unknown>;
type QAStatus = 'running' | 'done' | 'error' | 'aborted';

type QAToolRound = PaperToolRoundLike;

interface QAMessage extends PaperPushState {
  role: 'user' | 'assistant';
  content: string;
  timestamp?: number;
  toolRounds?: QAToolRound[];
  status?: QAStatus;
  _qaTaskId?: string;
  _qaWake?: () => void;
}

interface QAPollResponse {
  ok: boolean;
  status?: number;
  json(): Promise<JsonObject>;
}

interface PaperQAApi {
  qaStart(body: JsonObject): Promise<JsonObject>;
  qaPoll(taskId: string, cursor: number): Promise<QAPollResponse | null>;
  qaAbort?(taskId: string): Promise<unknown>;
}

type QAElement = HTMLElement & {
  _qaCls?: string;
  _qaSig?: string;
  _qaMessage?: QAMessage;
  _qaPaperId?: string;
  _paperBatchAmbiguous?: boolean;
  _paperRoundOwners?: QAToolRound[];
};
type QAContainer = HTMLElement & { _qaPaperId?: string };

type PaperQAWindow = Window & {
  Api?: { paper?: PaperQAApi };
  Icon?: (name: string, size?: number) => string;
  t?: (key: string) => string;
  renderMarkdown?: (text: string) => string;
  renderToolRoundsHTML?: (rounds: QAToolRound[], running: boolean) => string;
  errorEnvelopeMessage?: (error: unknown) => string;
  debugLog?: (message: string, level?: string) => void;
  _paperQAHistory?: QAMessage[];
  _paperQAStreaming?: boolean;
  _paperQAAbort?: AbortController | null;
  _paperParsedText?: string;
  _activePaperId?: string;
  _paperHash?: string;
  _i18nLang?: string;
  _paperReportModel?: string;
  _paperFileName?: string;
  _paperActiveTab?: string;
  _ensurePaperText?: () => Promise<boolean>;
  _saveActivePaperState?: (scope?: PaperSaveScope) => unknown;
  _switchPaperTab?: (tab: string) => void;
  _setPaperMobileView?: (view: string) => void;
  _qaMsgInnerHtml?: typeof qaMsgInnerHtml;
  _renderPaperQA?: typeof renderPaperQA;
  _sendPaperQuestion?: typeof sendPaperQuestion;
  _pollQATask?: typeof pollQATask;
  _applyQAEvent?: typeof applyQAEvent;
  _paperAskQuestion?: typeof paperAskQuestion;
  _quotePaperSelection?: typeof quotePaperSelection;
  _askAboutPaperSelection?: typeof askAboutPaperSelection;
  _hidePaperQuoteBar?: typeof hidePaperQuoteBar;
  _handlePaperTextSelection?: typeof handlePaperTextSelection;
  _destroyPaperQA?: typeof destroyPaperQA;
};

function globals(): PaperQAWindow {
  return featureRegistry as unknown as PaperQAWindow;
}

function api(): PaperQAApi {
  const paper = globals().Api?.paper;
  if (!paper) throw new Error('Paper Q&A API unavailable');
  return paper;
}

function stringValue(value: unknown): string {
  return typeof value === 'string' ? value : '';
}

function translate(key: I18nKey, fallback: string = key): string {
  const helper = globals().t;
  return typeof helper === 'function' ? helper(key) : fallback;
}

function icon(name: string, size: number): string {
  const helper = globals().Icon;
  return typeof helper === 'function' ? helper(name, size) : '';
}

function history(): QAMessage[] {
  const state = globals();
  state._paperQAHistory ??= [];
  return state._paperQAHistory;
}

function errorMessage(error: unknown, fallback: string): string {
  const helper = globals().errorEnvelopeMessage;
  if (typeof helper === 'function') {
    const message = helper(error);
    if (message) return message;
  }
  if (error instanceof Error && error.message) return error.message;
  return stringValue(error) || fallback;
}

function qaStartIsCurrent(assistant: QAMessage, paperId: string): boolean {
  return String(globals()._activePaperId || '') === paperId
    && assistant.status === 'running'
    && history().includes(assistant);
}

/** Build one Q&A bubble while reusing the canonical Turn tool-round & markdown renderers. */
export function qaMsgInnerHtml(message: QAMessage): string {
  const isUser = message.role === 'user';
  let inner = '';
  const toolRounds = message.toolRounds ?? [];
  const renderTools = globals().renderToolRoundsHTML;
  if (!isUser && toolRounds.length && typeof renderTools === 'function') {
    inner += '<div class="paper-qa-tools">'
      + renderTools(toolRounds, message.status === 'running') + '</div>';
  }
  if (isUser) {
    inner += `<div class="paper-qa-msg-content">${escape(message.content)}</div>`;
  } else if (message.content) {
    const render = globals().renderMarkdown;
    const body = typeof render === 'function'
      ? render(message.content)
      : escape(message.content);
    inner += `<div class="paper-qa-msg-content">${body}</div>`;
  } else if (message.status === 'running') {
    inner += '<div class="paper-qa-msg-content paper-qa-thinking">'
      + '<span class="thinking-dot"></span></div>';
  }
  return inner;
}

/** Reconcile message nodes in place so streaming only repaints the active bubble. */
export function renderPaperQA(): void {
  const container = document.getElementById('paperQAMessages') as QAContainer | null;
  if (!container) return;
  const paperId = String(globals()._activePaperId || '');
  const samePaper = container._qaPaperId === paperId;
  const active = container.ownerDocument.activeElement as HTMLElement | null;
  const focusedInside = Boolean(active && container.contains(active));
  if (!samePaper && container._qaPaperId !== undefined) container.replaceChildren();
  container._qaPaperId = paperId;
  const restoreFocus = () => {
    if (!focusedInside || !active || !container.isConnected) return;
    const now = container.ownerDocument.activeElement;
    if (now !== active && now !== container.ownerDocument.body) return;
    let unavailable = !active.isConnected;
    for (let node: HTMLElement | null = active; node && node !== container && !unavailable; node = node.parentElement) {
      const style = container.ownerDocument.defaultView?.getComputedStyle(node);
      unavailable = node.hidden || node.inert || style?.display === 'none' || style?.visibility === 'hidden';
    }
    if (!unavailable) return;
    const header = active.isConnected
      ? active.closest('.ptool-panel')?.querySelector<HTMLButtonElement>(':scope > button.ptool-panel-header') : null;
    if (header && container.contains(header)) {
      header.focus({ preventScroll: true });
      if (container.ownerDocument.activeElement === header) return;
    }
    if (!container.hasAttribute('tabindex')) container.tabIndex = -1;
    container.focus({ preventScroll: true });
  };

  const messages = history();
  if (messages.length === 0) {
    const starterPairs = [
      ['paper.qaStarterProblem', 'paper.workbenchQuestionProblem'],
      ['paper.qaStarterMethod', 'paper.workbenchQuestionMethod'],
      ['paper.qaStarterEvidence', 'paper.workbenchQuestionEvidence'],
      ['paper.qaStarterLimits', 'paper.workbenchQuestionLimits'],
    ] as const;
    safeLitRender(
      html`<div class="paper-qa-empty">
        <div class="paper-qa-empty-icon">${unsafeHTML(icon('messageCircle', 32))}</div>
        <p>${translate('paper.qaEmptyTitle')}</p>
        <p class="paper-qa-hint">${translate('paper.qaEmptyHint')}</p>
        <div class="paper-qa-starters">
          ${starterPairs.map(([label, question]) => {
            const btn = createButton({
              label: translate(label),
              variant: 'secondary',
              onClick: () => paperAskQuestion(translate(question)),
            });
            return html`<div class="paper-qa-starter">
              ${btn}
              <p>${translate(question)}</p>
            </div>`;
          })}
        </div>
      </div>`,
      container,
    );
    restoreFocus();
    return;
  }

  const first = container.firstElementChild;
  if (first && !first.classList.contains('paper-qa-msg')) clearLitContainer(container);
  const nearBottom = container.scrollHeight - container.scrollTop
    - container.clientHeight < 80;
  let changed = false;
  const existing = new Map<QAMessage, QAElement[]>();
  for (const child of Array.from(container.children) as QAElement[]) {
    if (!child._qaMessage || child._qaPaperId !== paperId) continue;
    const nodes = existing.get(child._qaMessage) ?? [];
    nodes.push(child);
    existing.set(child._qaMessage, nodes);
  }

  messages.forEach((message, index) => {
    const className = `paper-qa-msg ${message.role === 'user'
      ? 'paper-qa-user' : 'paper-qa-assistant'}`;
    const inner = qaMsgInnerHtml(message);
    let node = existing.get(message)?.shift();
    if (!node) {
      node = document.createElement('div') as QAElement;
      node._qaMessage = message;
      node._qaPaperId = paperId;
    }
    const before = container.children[index] ?? null;
    if (node !== before) moveRetainedNodeBefore(container, node, before);
    if (node._qaCls !== className) {
      node.className = className;
      node._qaCls = className;
    }
    const signature = `${globals()._i18nLang ?? ''}:${message.status ?? 'done'}:${inner}`;
    const rounds = message.toolRounds ?? [];
    const sameRounds = node._paperRoundOwners?.length === rounds.length
      && rounds.every((round, idx) => node!._paperRoundOwners![idx] === round);
    if (node._qaSig !== signature || node._paperBatchAmbiguous || !sameRounds) {
      reconcilePaperToolMarkup(node, inner, rounds);
      node._qaSig = signature;
      if (message.role === 'assistant' && (!message.status || message.status === 'done')) {
        decoratePaperEvidence(node);
      }
      changed = true;
    }
  });
  while (container.children.length > messages.length) {
    container.lastElementChild?.remove();
    changed = true;
  }
  if (changed && nearBottom) container.scrollTop = container.scrollHeight;
  restoreFocus();
}

const activeMessages = new Set<QAMessage>();
let pendingSendTimer: number | null = null;

function scheduleSendQuestion(): void {
  if (pendingSendTimer != null) window.clearTimeout(pendingSendTimer);
  pendingSendTimer = window.setTimeout(() => {
    pendingSendTimer = null;
    void sendPaperQuestion();
  }, 100);
}

/** Fold a task event into the current assistant message using the shared Paper tool reducer. */
export function applyQAEvent(
  assistant: QAMessage,
  event: PaperPushEvent,
): boolean {
  const rounds = assistant.toolRounds ??= [];
  if (event.type === 'tool_start' || event.type === 'tool_done' || event.type === 'tool_progress') {
    return applyPaperToolRoundEvent(rounds, event);
  }
  if (event.type === 'delta') {
    assistant.content += stringValue(event.delta);
    return true;
  }
  if (event.type === 'delta_reset') {
    assistant.content = '';
    return true;
  }
  return false;
}

/** Observe a headless Paper QA task via canonical push-first transport + Conversation Sync v3 wake. */
export async function pollQATask(
  taskId: string,
  assistant: QAMessage,
  startPaperId: string,
): Promise<void> {
  assistant._qaTaskId = taskId;
  activeMessages.add(assistant);
  const convId = paperSessionConversationId(activePaperHash() || startPaperId);

  try {
    await observePaperTask<QAMessage, JsonObject>({
      channel: 'paper',
      taskId,
      conversationId: convId || undefined,
      state: assistant,
      fallbackIntervalMs: 700,
      isCurrent: () => activeMessages.has(assistant),
      registerWake: (wake) => {
        assistant._qaWake = wake;
      },
      readPage: (id, cursor) => api().qaPoll(id, cursor),
      onPushEvent(event) {
        if (startPaperId !== globals()._activePaperId) return;
        let dirty = Boolean(paperIngestEvent(
          assistant,
          event,
          (_current, accepted) => applyQAEvent(assistant, accepted),
        ));
        if (event.type === 'done') {
          assistant.status = 'done';
          assistant.toolRounds?.forEach(finishPaperBatchProgress);
          const resultObj = event.result && typeof event.result === 'object'
            ? event.result as JsonObject : null;
          const answer = stringValue(event.answer || resultObj?.content || resultObj?.text);
          if (answer) assistant.content = answer;
          dirty = true;
        } else if (event.type === 'error') {
          assistant.status = 'error';
          assistant.toolRounds?.forEach(finishPaperBatchProgress);
          dirty = true;
        }
        if (dirty) renderPaperQA();
      },
      onNotFound() {
        assistant.status = 'error';
        assistant.content ||= translate('paper.qaExpired', 'Q&A task expired.');
        if (startPaperId === globals()._activePaperId) renderPaperQA();
      },
      onPage(data, cursor) {
        if (data.ok === false) throw new Error(stringValue(data.error) || 'Poll failed');
        const replay = taskReplayIngestPage(
          assistant,
          data,
          (_current, event) => applyQAEvent(assistant, event),
          cursor,
        );
        if (data.status === 'done') {
          assistant.status = 'done';
          assistant.toolRounds?.forEach(finishPaperBatchProgress);
          const resultObj = data.result && typeof data.result === 'object'
            ? data.result as JsonObject : null;
          const answer = stringValue(data.answer || resultObj?.content || resultObj?.text);
          if (answer) assistant.content = answer;
          if (startPaperId === globals()._activePaperId) renderPaperQA();
          return { nextCursor: replay.nextCursor, settled: true };
        }
        if (data.status === 'error') {
          assistant.status = 'error';
          assistant.toolRounds?.forEach(finishPaperBatchProgress);
          assistant.content += '\n\n' + icon('alertTriangle', 14) + ' '
            + `${translate('paper.qaError', 'Error')}: `
            + errorMessage(data.error, 'Error');
          if (startPaperId === globals()._activePaperId) renderPaperQA();
          return { nextCursor: replay.nextCursor, settled: true };
        }
        if (data.status === 'aborted') {
          assistant.status = 'aborted';
          assistant.toolRounds?.forEach(finishPaperBatchProgress);
          if (startPaperId === globals()._activePaperId) renderPaperQA();
          return { nextCursor: replay.nextCursor, settled: true };
        }
        if (startPaperId === globals()._activePaperId) renderPaperQA();
        return { nextCursor: replay.nextCursor, settled: false };
      },
    });
  } finally {
    assistant._qaWake = undefined;
    activeMessages.delete(assistant);
  }
}

/** Start a paper-grounded question bound to the headless Paper Session. */
export async function sendPaperQuestion(): Promise<void> {
  const input = document.getElementById('paperQAInput') as HTMLTextAreaElement | null;
  const question = input?.value.trim() ?? '';
  const state = globals();
  if (!question || state._paperQAStreaming) return;
  const messages = history();
  const paperHash = canonicalPaperHash(activePaperHash());
  if (!paperHash && !state._paperParsedText) {
    const available = await state._ensurePaperText?.();
    if (messages !== history() || state._paperQAStreaming) return;
    if (!available) {
      state.debugLog?.(
        'No paper text available — PDF may be scanned or parsing failed',
        'warning',
      );
      return;
    }
  }
  let paperText = stringValue(state._paperParsedText);

  const recent = messages.slice(-10).map((message) => ({
    role: message.role,
    content: message.content,
  }));
  messages.push({ role: 'user', content: question, timestamp: Date.now() });
  const assistant: QAMessage = {
    role: 'assistant',
    content: '',
    timestamp: Date.now(),
    toolRounds: [],
    status: 'running',
  };
  messages.push(assistant);
  if (input) input.value = '';
  state._paperQAStreaming = true;
  renderPaperQA();

  const startPaperId = state._activePaperId || '';
  const conversationId = ensurePaperHeadlessSession(paperHash || startPaperId);
  try {
    const startBody: JsonObject = {
      question,
      lang: state._i18nLang === 'zh' ? 'zh' : 'en',
      history: recent,
      model: state._paperReportModel || undefined,
      title: state._paperFileName || '',
      ...(conversationId ? { conversation_id: conversationId } : {}),
    };
    if (paperHash) startBody.paper_hash = paperHash;
    else startBody.paper_text = paperText;

    let data: JsonObject;
    try {
      data = await api().qaStart(startBody);
    } catch (error: unknown) {
      if (
        !paperHash
        || !paperSourceRetryRequired(error)
        || !qaStartIsCurrent(assistant, startPaperId)
      ) throw error;
      if (!paperText) {
        const available = await state._ensurePaperText?.();
        if (!qaStartIsCurrent(assistant, startPaperId)) return;
        if (!available) throw error;
        paperText = stringValue(state._paperParsedText);
      }
      if (!paperText) throw error;
      console.warn(
        '[Paper:QA] Stored source unavailable — retrying start with paper text',
      );
      data = await api().qaStart({
        ...startBody,
        paper_text: paperText,
      });
    }
    const taskId = stringValue(data.task_id);
    if (data.ok !== true || !taskId) {
      throw new Error(stringValue(data.error) || 'Q&A start failed');
    }
    if (!qaStartIsCurrent(assistant, startPaperId)) {
      await api().qaAbort?.(taskId);
      return;
    }
    const resolvedHash = canonicalPaperHash(data.paper_hash);
    if (resolvedHash) {
      setActivePaperHash(resolvedHash);
    }
    await pollQATask(taskId, assistant, startPaperId);
  } catch (error: unknown) {
    if (messages !== history()) return;
    assistant.status = 'error';
    assistant.content += '\n\n' + icon('alertTriangle', 14) + ' '
      + `${translate('paper.qaError', 'Error')}: `
      + errorMessage(error, translate('paper.qaFailed', 'Q&A failed'));
    renderPaperQA();
    console.warn('[Paper:QA] failed:', error);
  } finally {
    if (messages === history()) {
      state._paperQAStreaming = false;
      state._paperQAAbort = null;
      state._saveActivePaperState?.('qa');
    }
  }
}

/** Switch to Q&A, seed a complete question and send it. */
export function paperAskQuestion(value: string): void {
  const text = String(value || '').trim();
  if (!text) return;
  const state = globals();
  if (state._paperActiveTab !== 'qa') state._switchPaperTab?.('qa');
  state._setPaperMobileView?.('reader');
  const input = document.getElementById('paperQAInput') as HTMLTextAreaElement | null;
  if (!input) return;
  input.value = text;
  input.focus();
  scheduleSendQuestion();
}

export function quotePaperSelection(): void {
  const selection = window.getSelection();
  const text = selection?.toString().trim();
  const input = document.getElementById('paperQAInput') as HTMLTextAreaElement | null;
  if (!selection || !text || !input) return;
  const state = globals();
  if (state._paperActiveTab !== 'qa') state._switchPaperTab?.('qa');
  state._setPaperMobileView?.('reader');
  input.value = `> ${text.replace(/\n/g, '\n> ')}\n\n${input.value}`;
  input.focus();
  selection.removeAllRanges();
  hidePaperQuoteBar();
}

export function askAboutPaperSelection(): void {
  const selection = window.getSelection();
  const text = selection?.toString().trim();
  const input = document.getElementById('paperQAInput') as HTMLTextAreaElement | null;
  if (!selection || !text || !input) return;
  const state = globals();
  if (state._paperActiveTab !== 'qa') state._switchPaperTab?.('qa');
  state._setPaperMobileView?.('reader');
  input.value = `> ${text.replace(/\n/g, '\n> ')}\n\n${translate('paper.qaExplainSelection', 'Explain this part of the paper.')}`;
  selection.removeAllRanges();
  hidePaperQuoteBar();
  scheduleSendQuestion();
}

function setBarDisplay(bar: HTMLElement | null, display: 'none' | 'flex'): void {
  if (bar && bar.style.display !== display) bar.style.display = display;
}

export function hidePaperQuoteBar(): void {
  setBarDisplay(document.getElementById('paperQuoteBtn'), 'none');
  setBarDisplay(document.getElementById('paperReportQuoteBtn'), 'none');
}

export function handlePaperTextSelection(): void {
  const selection = window.getSelection();
  const text = selection?.toString().trim();
  const pdfBar = document.getElementById('paperQuoteBtn');
  const reportBar = document.getElementById('paperReportQuoteBtn');
  if (!selection || !text || text.length < 3 || selection.rangeCount === 0) {
    setBarDisplay(reportBar, 'none');
    setBarDisplay(pdfBar, 'none');
    return;
  }

  const viewer = document.getElementById('paperPdfViewer');
  if (pdfBar && viewer?.contains(selection.anchorNode) && viewer.contains(selection.focusNode)) {
    const left = document.querySelector<HTMLElement>('.paper-left');
    if (!left) {
      setBarDisplay(reportBar, 'none');
      setBarDisplay(pdfBar, 'none');
      return;
    }
    const rect = selection.getRangeAt(0).getBoundingClientRect();
    const bounds = left.getBoundingClientRect();
    setBarDisplay(reportBar, 'none');
    setBarDisplay(pdfBar, 'flex');
    pdfBar.style.top = `${rect.top - bounds.top - 40}px`;
    pdfBar.style.left = `${Math.max(
      4, rect.left - bounds.left + rect.width / 2 - 80,
    )}px`;
    return;
  }

  const report = [...document.querySelectorAll('.paper-report-article')]
    .find(article => article.contains(selection.anchorNode) && article.contains(selection.focusNode));
  if (reportBar && report) {
    const right = document.querySelector<HTMLElement>('.paper-right');
    if (!right) {
      setBarDisplay(reportBar, 'none');
      setBarDisplay(pdfBar, 'none');
      return;
    }
    const rect = selection.getRangeAt(0).getBoundingClientRect();
    const bounds = right.getBoundingClientRect();
    const rightWidth = right.clientWidth;
    setBarDisplay(pdfBar, 'none');
    setBarDisplay(reportBar, 'flex');
    const barWidth = reportBar.offsetWidth;
    reportBar.style.top = `${Math.max(4, rect.top - bounds.top - 40)}px`;
    reportBar.style.left = `${Math.min(Math.max(4, rightWidth - barWidth - 4), Math.max(
      4, rect.left - bounds.left + rect.width / 2 - 80,
    ))}px`;
    return;
  }

  setBarDisplay(reportBar, 'none');
  setBarDisplay(pdfBar, 'none');
}

export function destroyPaperQA(): void {
  destroyPaperEvidence();
  if (pendingSendTimer != null) {
    window.clearTimeout(pendingSendTimer);
    pendingSendTimer = null;
  }
  const state = globals();
  const snapshot = [...activeMessages];
  activeMessages.clear();
  state._paperQAAbort?.abort();
  state._paperQAAbort = null;
  state._paperQAStreaming = false;
  for (const message of snapshot) {
    paperDetachPush(message);
    message._qaWake?.();
    const taskId = message._qaTaskId;
    if (taskId && state.Api?.paper?.qaAbort) {
      void state.Api.paper.qaAbort(taskId).catch(() => undefined);
    }
  }
}

export function installPaperQAGlobals(): void {
  const target = globals();
  target._qaMsgInnerHtml = qaMsgInnerHtml;
  target._renderPaperQA = renderPaperQA;
  target._sendPaperQuestion = sendPaperQuestion;
  target._pollQATask = pollQATask;
  target._applyQAEvent = applyQAEvent;
  target._paperAskQuestion = paperAskQuestion;
  target._quotePaperSelection = quotePaperSelection;
  target._askAboutPaperSelection = askAboutPaperSelection;
  target._hidePaperQuoteBar = hidePaperQuoteBar;
  target._handlePaperTextSelection = handlePaperTextSelection;
  target._destroyPaperQA = destroyPaperQA;
}

installPaperQAGlobals();
