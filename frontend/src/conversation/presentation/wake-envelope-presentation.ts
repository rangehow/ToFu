/**
 * Pure presentation parser for internal Coordinator / Lead / Watchdog wake
 * and settlement envelopes.
 *
 * Separates human-scannable executive facts (headline, status, plain-language
 * highlights, clean summary prose) from technical plumbing (assignment IDs,
 * commit SHAs, branch/workspace paths, raw JSON Details, XML wrapper tags,
 * internal tool-call directives) so Classic Chat shows a calm executive card
 * and folds all verbatim technical metadata into a collapsible details block.
 *
 * DOM-free; never mutates Turn authority; preserves 100% lossless raw payload.
 */
import type { InternalWakePresentation, LocalizeFn } from './lead-signal-classification';

import { isScriptRelay } from './swarm-launch-summary';

export interface WakeHighlight {
  readonly label: string;
  readonly value: string;
  readonly tone?: 'default' | 'success' | 'warning' | 'danger' | 'info';
}

export interface WakeTechnicalEntry {
  readonly key: string;
  readonly value: string;
}

export interface WakeEnvelopePresentation {
  /** True when technical plumbing (protocol headers, XML/JSON envelopes, IDs,
   *  commit SHAs, or raw Details blobs) was separated out of the raw brief. */
  readonly isStructuredEnvelope: boolean;
  /** Calm, one-line preview safe for the collapsed header row. */
  readonly executivePreview: string;
  /** Primary subject/title extracted from the envelope, if distinct. */
  readonly headline: string;
  /** Concise human-facing key facts rendered above the prose summary. */
  readonly highlights: readonly WakeHighlight[];
  /** Cleaned human-readable Markdown body (empty when only metadata existed). */
  readonly summaryMarkdown: string;
  /** Extracted technical metadata folded into the collapsible details section. */
  readonly technicalMetadata: readonly WakeTechnicalEntry[];
  /** Verbatim original payload kept lossless inside the technical fold. */
  readonly rawPayload: string;
}

const TECHNICAL_PREVIEW_RE = /(?:<\/?[a-z][a-z0-9_:-]*(?:\s[^<>]*)?\/?>|\{\s*"[^"]+"\s*:|\b(?:assignment_id|dispatch_id|worker|conversation_id|watch_id|commit_sha|head_sha|request_id|turn_id)\s*=)/i;

const BRACKET_HEADER_RE = /^\[([^\]]+)\]\s*$/;
const XML_WRAPPER_LINE_RE = /^<\/?([a-zA-Z][a-zA-Z0-9_:-]*)(?:\s+[^<>]*)?\/?>$/;
const XML_INLINE_TAG_RE = /<([a-zA-Z][a-zA-Z0-9_:-]*)(?:\s+([^<>]*))?>([\s\S]*?)<\/\1>/g;
const KV_TOKEN_RE = /\b([a-zA-Z][a-zA-Z0-9_-]*)=([^\s·\]]+)/g;
const INTERNAL_DIRECTIVE_RE = /^Next step:\s*call\s+`?(?:conversations_snapshot|conversation_tail|conversation_intervene|poll|get_project_assignment|update_task_progress|review_project_work)\b/i;

const TECHNICAL_FIELD_KEYS = new Set([
  'assignment_id', 'assignmentid', 'dispatch_id', 'dispatchid',
  'worker', 'worker_id', 'worker_conv_id', 'conversation_id', 'conversationid',
  'workspace', 'project_path', 'projectpath', 'branch',
  'head commit', 'head_sha', 'commit', 'commit_sha', 'checkpoint_sha',
  'watch_id', 'watchid', 'request_id', 'requestid', 'turn_id', 'turnid',
  'idempotency_key', 'revision', 'binding_revision', 'severity',
  'details', 'diff stat', 'raw_directive', 'envelope',
]);

const WATCH_EVENT_LABELS: Readonly<Record<string, readonly [string, string]>> = {
  waiting_for_user: ['conversation.wake.event.waitingForUser', 'Waiting for input'],
  completed: ['conversation.wake.event.completed', 'Completed'],
  failed: ['conversation.wake.event.failed', 'Failed'],
  cancelled: ['conversation.wake.event.cancelled', 'Cancelled'],
  interrupted: ['conversation.wake.event.interrupted', 'Interrupted'],
  stalled: ['conversation.wake.event.stalled', 'Stalled'],
  idle: ['conversation.wake.event.idle', 'Idle'],
};

function humanizeStatusValue(raw: string, localize: LocalizeFn): string {
  const key = raw.trim().toLowerCase();
  const entry = Object.prototype.hasOwnProperty.call(WATCH_EVENT_LABELS, key)
    ? WATCH_EVENT_LABELS[key]
    : undefined;
  return entry ? localize(entry[0], entry[1]) : raw.trim();
}

function firstCleanLine(markdown: string): string {
  for (const rawLine of markdown.split('\n')) {
    const line = rawLine.trim();
    if (!line) continue;
    if (XML_WRAPPER_LINE_RE.test(line)) continue;
    if (line === '{' || line === '}' || line === '```' || line.startsWith('```')) continue;
    const stripped = line.replace(/^[#>*\-\s]+/, '').trim();
    if (stripped) return stripped;
  }
  return '';
}

function sanitizePreview(
  rawPreview: string,
  headline: string,
  summaryMarkdown: string,
  localize: LocalizeFn,
): string {
  const trimmed = rawPreview.trim();
  if (trimmed && !TECHNICAL_PREVIEW_RE.test(trimmed)) {
    return trimmed;
  }
  if (headline && !TECHNICAL_PREVIEW_RE.test(headline)) {
    return headline;
  }
  const cleanSummary = firstCleanLine(summaryMarkdown);
  if (cleanSummary && !TECHNICAL_PREVIEW_RE.test(cleanSummary)) {
    return cleanSummary;
  }
  if (!trimmed) return '';
  // Strip XML tags, JSON fragments, and key=value plumbing as a last resort.
  const withoutTags = trimmed
    .replace(/<\/?[a-zA-Z][a-zA-Z0-9_:-]*(?:\s+[^<>]*)?\/?>/g, ' ')
    .replace(/\{[^{}]*\}/g, ' ')
    .replace(/\b(?:assignment_id|dispatch_id|worker|conversation_id|watch_id|commit_sha|head_sha|request_id|turn_id)=[^\s·\]]+/gi, ' ')
    .replace(/\bstatus=([a-z_]+)/gi, (_m, status: string) => humanizeStatusValue(status, localize))
    .replace(/[·|]\s*[·|]+/g, '·')
    .replace(/^\s*[·|\[\]-]+\s*|\s*[·|\[\]-]+\s*$/g, '')
    .replace(/\s+/g, ' ')
    .trim();
  return withoutTags || headline || cleanSummary;
}

function pushUniqueMeta(target: WakeTechnicalEntry[], key: string, value: string): void {
  const cleanKey = key.trim();
  const cleanVal = value.trim();
  if (!cleanKey || !cleanVal) return;
  if (target.some((entry) => entry.key === cleanKey && entry.value === cleanVal)) return;
  target.push({ key: cleanKey, value: cleanVal });
}

function parseJsonEnvelope(
  trimmed: string,
  localize: LocalizeFn,
): Omit<WakeEnvelopePresentation, 'executivePreview' | 'rawPayload'> | null {
  if (!trimmed.startsWith('{') || !trimmed.endsWith('}')) return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(trimmed);
  } catch {
    return null;
  }
  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return null;
  const obj = parsed as Record<string, unknown>;
  const technicalMetadata: WakeTechnicalEntry[] = [];
  const highlights: WakeHighlight[] = [];
  let headline = '';
  const proseParts: string[] = [];

  for (const [k, v] of Object.entries(obj)) {
    if (v === null || v === undefined || v === '') continue;
    const lower = k.toLowerCase();
    const asStr = typeof v === 'string' ? v.trim() : JSON.stringify(v);
    if (!asStr) continue;
    if (lower === 'title' || lower === 'subject' || lower === 'task') {
      if (!headline) headline = asStr;
      highlights.push({ label: localize('conversation.wake.field.task', 'Task'), value: asStr });
    } else if (lower === 'status' || lower === 'event' || lower === 'outcome') {
      const friendly = humanizeStatusValue(asStr, localize);
      highlights.push({
        label: localize('conversation.wake.field.status', 'Status'),
        value: friendly,
        tone: lower === 'status' && asStr === 'failed' ? 'danger'
          : asStr === 'completed' ? 'success' : 'info',
      });
    } else if (lower === 'error' || lower === 'reason' || lower === 'cancellation') {
      highlights.push({
        label: localize('conversation.wake.field.error', 'Issue'),
        value: asStr,
        tone: 'danger',
      });
    } else if (lower === 'summary' || lower === 'message' || lower === 'output' || lower === 'result') {
      proseParts.push(asStr);
    } else {
      pushUniqueMeta(technicalMetadata, k, asStr);
    }
  }

  return {
    isStructuredEnvelope: true,
    headline,
    highlights,
    summaryMarkdown: proseParts.join('\n\n'),
    technicalMetadata,
  };
}

function parseXmlEnvelope(
  trimmed: string,
  localize: LocalizeFn,
): Omit<WakeEnvelopePresentation, 'executivePreview' | 'rawPayload'> | null {
  const openMatch = /^<([a-zA-Z][a-zA-Z0-9_:-]*)(\s[^<>]*)?>[\s\S]*<\/\1>$/.exec(trimmed);
  if (!openMatch) return null;
  const rootTag = openMatch[1];
  const rootAttrs = openMatch[2] || '';
  const innerStart = trimmed.indexOf('>') + 1;
  const innerEnd = trimmed.lastIndexOf(`</${rootTag}>`);
  const inner = innerEnd > innerStart ? trimmed.slice(innerStart, innerEnd).trim() : '';

  const technicalMetadata: WakeTechnicalEntry[] = [];
  const highlights: WakeHighlight[] = [];
  let headline = '';
  const proseParts: string[] = [];

  pushUniqueMeta(technicalMetadata, 'envelope', `<${rootTag}>`);
  for (const attr of rootAttrs.matchAll(/([a-zA-Z][a-zA-Z0-9_:-]*)\s*=\s*"([^"]*)"/g)) {
    const attrKey = attr[1].toLowerCase();
    if (attrKey === 'status' || attrKey === 'event') {
      highlights.push({
        label: localize('conversation.wake.field.status', 'Status'),
        value: humanizeStatusValue(attr[2], localize),
      });
    } else {
      pushUniqueMeta(technicalMetadata, attr[1], attr[2]);
    }
  }

  let matchedChildren = false;
  let remainder = inner;
  for (const match of inner.matchAll(XML_INLINE_TAG_RE)) {
    matchedChildren = true;
    const tag = match[1];
    const lower = tag.toLowerCase();
    const content = (match[3] || '').trim();
    remainder = remainder.replace(match[0], '').trim();
    if (!content) continue;
    if (lower === 'title' || lower === 'task' || lower === 'subject') {
      if (!headline) headline = content;
      highlights.push({ label: localize('conversation.wake.field.task', 'Task'), value: content });
    } else if (lower === 'status' || lower === 'event' || lower === 'outcome') {
      highlights.push({
        label: localize('conversation.wake.field.status', 'Status'),
        value: humanizeStatusValue(content, localize),
      });
    } else if (lower === 'error' || lower === 'cancellation' || lower === 'reason') {
      highlights.push({
        label: localize('conversation.wake.field.error', 'Issue'),
        value: content,
        tone: 'danger',
      });
    } else if (lower === 'summary' || lower === 'message' || lower === 'output' || lower === 'body' || lower === 'result') {
      proseParts.push(content);
    } else {
      pushUniqueMeta(technicalMetadata, tag, content);
    }
  }

  if (!matchedChildren && inner) {
    proseParts.push(inner);
  } else if (remainder) {
    proseParts.push(remainder);
  }

  return {
    isStructuredEnvelope: true,
    headline,
    highlights,
    summaryMarkdown: proseParts.join('\n\n'),
    technicalMetadata,
  };
}

function parseProtocolTextEnvelope(
  markdown: string,
  localize: LocalizeFn,
): Omit<WakeEnvelopePresentation, 'executivePreview' | 'rawPayload'> | null {
  const lines = markdown.replace(/\r\n?/g, '\n').split('\n');
  let cursor = 0;
  while (cursor < lines.length && !lines[cursor].trim()) cursor += 1;
  if (cursor >= lines.length) return null;

  const first = lines[cursor].trim();
  const headerMatch = BRACKET_HEADER_RE.exec(first);
  const hasXmlLines = lines.some((line) => XML_WRAPPER_LINE_RE.test(line.trim()));
  if (!headerMatch && !hasXmlLines) {
    return null;
  }

  const technicalMetadata: WakeTechnicalEntry[] = [];
  const highlights: WakeHighlight[] = [];
  let headline = '';

  if (headerMatch) {
    const headerBody = headerMatch[1].trim();
    pushUniqueMeta(technicalMetadata, 'envelope', first);
    // Extract inline key=value tokens from the bracket header (e.g. assignment_id=..., worker=..., status=...).
    for (const kv of headerBody.matchAll(KV_TOKEN_RE)) {
      const key = kv[1];
      const val = kv[2];
      const lower = key.toLowerCase();
      if (lower === 'status') {
        highlights.push({
          label: localize('conversation.wake.field.status', 'Status'),
          value: humanizeStatusValue(val, localize),
          tone: val === 'completed' ? 'success' : val === 'failed' ? 'danger' : 'info',
        });
      } else {
        pushUniqueMeta(technicalMetadata, key, val);
      }
    }
    // Handle `[Conversation Watch Event: waiting_for_user]` or `[Project report relay: ToFu]`
    const colonIdx = headerBody.indexOf(':');
    if (colonIdx > 0) {
      const afterColon = headerBody.slice(colonIdx + 1).trim();
      if (afterColon && !KV_TOKEN_RE.test(afterColon)) {
        const lowerHeader = headerBody.slice(0, colonIdx).toLowerCase();
        if (lowerHeader.includes('watch event')) {
          highlights.push({
            label: localize('conversation.wake.field.event', 'Event'),
            value: humanizeStatusValue(afterColon, localize),
            tone: 'info',
          });
        } else if (!headline) {
          headline = afterColon;
        }
      }
    }
    cursor += 1;
  }

  const proseLines: string[] = [];
  let collectingDiffStat = false;
  const diffStatLines: string[] = [];
  let inWorkerOutput = false;

  for (let i = cursor; i < lines.length; i += 1) {
    const line = lines[i];
    const trimmed = line.trim();

    if (collectingDiffStat) {
      if (!trimmed || /^(?:Error|Cancellation|Worker final output|Auto-launched|Blocked|Summary):/i.test(trimmed)) {
        if (diffStatLines.length) {
          pushUniqueMeta(technicalMetadata, 'diff_stat', diffStatLines.join('\n'));
          diffStatLines.length = 0;
        }
        collectingDiffStat = false;
      } else {
        diffStatLines.push(line);
        continue;
      }
    }

    if (!inWorkerOutput) {
      if (XML_WRAPPER_LINE_RE.test(trimmed)) {
        pushUniqueMeta(technicalMetadata, 'xml_tag', trimmed);
        continue;
      }
      if (INTERNAL_DIRECTIVE_RE.test(trimmed)) {
        pushUniqueMeta(technicalMetadata, 'raw_directive', trimmed);
        continue;
      }
      if (/^Diff stat:\s*$/i.test(trimmed)) {
        collectingDiffStat = true;
        continue;
      }
      if (/^Worker final output:\s*$/i.test(trimmed)) {
        inWorkerOutput = true;
        continue;
      }
      const fieldMatch = /^([A-Za-z][A-Za-z0-9 _-]{1,28}):\s*(.+)$/.exec(trimmed);
      if (fieldMatch) {
        const rawKey = fieldMatch[1].trim();
        const lowerKey = rawKey.toLowerCase();
        const val = fieldMatch[2].trim();
        if (lowerKey === 'title' || lowerKey === 'task') {
          if (!headline) headline = val;
          highlights.push({
            label: localize('conversation.wake.field.task', 'Task'),
            value: val,
          });
          continue;
        }
        if (lowerKey === 'event') {
          highlights.push({
            label: localize('conversation.wake.field.event', 'Event'),
            value: humanizeStatusValue(val, localize),
            tone: 'info',
          });
          continue;
        }
        if (lowerKey === 'summary') {
          if (!headline) headline = val;
          proseLines.push(val);
          continue;
        }
        if (lowerKey === 'error' || lowerKey === 'cancellation') {
          highlights.push({
            label: localize('conversation.wake.field.error', 'Issue'),
            value: val,
            tone: 'danger',
          });
          continue;
        }
        if (lowerKey === 'details' && (val.startsWith('{') || val.startsWith('['))) {
          pushUniqueMeta(technicalMetadata, 'Details', val);
          continue;
        }
        if (TECHNICAL_FIELD_KEYS.has(lowerKey)) {
          pushUniqueMeta(technicalMetadata, rawKey, val);
          continue;
        }
      }
    }

    proseLines.push(line);
  }

  if (diffStatLines.length) {
    pushUniqueMeta(technicalMetadata, 'diff_stat', diffStatLines.join('\n'));
  }

  const summaryMarkdown = proseLines.join('\n').trim();
  const isStructured = technicalMetadata.length > 0 || highlights.length > 0;
  if (!isStructured) return null;

  return {
    isStructuredEnvelope: true,
    headline,
    highlights,
    summaryMarkdown,
    technicalMetadata,
  };
}

/** Parse a wake / machine-brief Turn's markdown into an executive presentation
 *  plus a lossless collapsible technical metadata view. */
export function parseWakeEnvelopePresentation(
  markdown: string,
  wake: InternalWakePresentation | null,
  localize: LocalizeFn,
): WakeEnvelopePresentation {
  const trimmed = markdown.trim();
  if (isScriptRelay(trimmed)) {
    return {
      isStructuredEnvelope: true,
      executivePreview: localize('conversation.machineBrief.label', 'System task brief'),
      headline: '', highlights: [], summaryMarkdown: '', technicalMetadata: [], rawPayload: markdown,
    };
  }
  const structured = parseJsonEnvelope(trimmed, localize)
    ?? parseXmlEnvelope(trimmed, localize)
    ?? parseProtocolTextEnvelope(markdown, localize);

  if (!structured) {
    const previewSource = wake?.summary || firstCleanLine(markdown);
    return {
      isStructuredEnvelope: false,
      executivePreview: sanitizePreview(previewSource, '', markdown, localize),
      headline: '',
      highlights: [],
      summaryMarkdown: markdown,
      technicalMetadata: [],
      rawPayload: markdown,
    };
  }

  const previewSource = wake?.summary || structured.headline || firstCleanLine(structured.summaryMarkdown);
  return {
    ...structured,
    executivePreview: sanitizePreview(
      previewSource,
      structured.headline,
      structured.summaryMarkdown,
      localize,
    ),
    rawPayload: markdown,
  };
}
