/**
 * Responsibility: pure declarative lit-html views for the Log Noise Cleaning
 * banner details, AI compression button status, and before/after preview modal.
 * Entry points: renderLogCleanInfo, renderLogCleanDetails, renderAiCompressButton,
 * renderLogCleanPreview.
 * Dependencies: ../runtime (lit-html).
 */
import { html, nothing, type TemplateResult } from '../runtime';

export interface LogCleanOperation {
  desc: string;
  [key: string]: unknown;
}

export interface LogCleanResult {
  originalText: string;
  cleanedText: string;
  savedChars: number;
  savedPct: number;
  totalLines: number;
  ops?: LogCleanOperation[];
  no_noise?: boolean;
}

export type LogCleanTranslate = (
  key: string,
  vars?: Record<string, string | number>,
) => string;

export type AiCompressStatus = 'idle' | 'compressing' | 'retry';

function renderInlineStrong(text: string): Array<string | TemplateResult> {
  const parts: Array<string | TemplateResult> = [];
  const pattern = /<strong>(.*?)<\/strong>/g;
  let cursor = 0;
  let match: RegExpExecArray | null;
  while ((match = pattern.exec(text)) !== null) {
    if (match.index > cursor) parts.push(text.slice(cursor, match.index));
    parts.push(html`<strong>${match[1]}</strong>`);
    cursor = pattern.lastIndex;
  }
  if (cursor < text.length) parts.push(text.slice(cursor));
  return parts;
}

const iconCpuChip = () => html`
  <svg
    width="12"
    height="12"
    viewBox="0 0 24 24"
    fill="none"
    stroke="currentColor"
    stroke-width="2"
    stroke-linecap="round"
    stroke-linejoin="round"
    style="vertical-align:-1px"
    aria-hidden="true"
  >
    <rect width="16" height="16" x="4" y="4" rx="2"/>
    <rect width="6" height="6" x="9" y="9" rx="1"/>
    <path d="M15 2v2"/><path d="M15 20v2"/>
    <path d="M2 15h2"/><path d="M2 9h2"/>
    <path d="M20 15h2"/><path d="M20 9h2"/>
    <path d="M9 2v2"/><path d="M9 20v2"/>
  </svg>
`;

export function renderLogCleanInfo(
  result: LogCleanResult,
  t: LogCleanTranslate,
): TemplateResult {
  const summary = t('logClean.banner', {
    chars: result.savedChars.toLocaleString(),
    pct: result.savedPct,
  });
  return html`${renderInlineStrong(summary)}`;
}

export function renderLogCleanDetails(
  result: LogCleanResult,
): TemplateResult {
  const ops = result.ops ?? [];
  return html`${ops.map(op => html`<span class="log-clean-tag">• ${op.desc}</span>`)}`;
}

export function renderAiCompressButton(
  status: AiCompressStatus,
  t: LogCleanTranslate,
): TemplateResult {
  if (status === 'compressing') {
    return html`${iconCpuChip()} ${t('logClean.compressing')}`;
  }
  if (status === 'retry') {
    return html`${iconCpuChip()} ${t('logClean.retry')}`;
  }
  return html`${t('debug.aiCompress')}`;
}

function truncatedSnippet(text: string): string {
  if (text.length <= 3000) return text;
  return `${text.slice(0, 3000)}\n... (${(text.length - 3000).toLocaleString()} more chars)`;
}

export function renderLogCleanPreview(
  result: LogCleanResult,
  t: LogCleanTranslate,
): TemplateResult {
  const beforeLen = result.originalText.length;
  const afterLen = result.cleanedText.length;
  const ops = result.ops ?? [];

  return html`
    <div class="preview-text-panel" style="width:min(900px,90vw)" data-part="preview-dialog">
      <div class="preview-text-header" data-part="preview-header">
        <span class="preview-text-title">${t('logClean.previewTitle')}</span>
        <span class="preview-text-meta">
          ${t('logClean.previewMeta', {
            chars: result.savedChars.toLocaleString(),
            pct: result.savedPct,
          })}
        </span>
      </div>
      <div style="padding:16px 20px;overflow-y:auto;max-height:calc(85vh - 60px)" data-part="preview-body">
        <div class="log-clean-compare">
          ${ops.length > 0
            ? html`
              <div class="log-clean-breakdown">
                ${ops.map(op => html`
                  <div class="log-clean-breakdown-item">
                    <span class="log-clean-breakdown-icon">•</span>
                    <span>${op.desc}</span>
                  </div>
                `)}
              </div>
            `
            : nothing}
          <div class="log-clean-section">
            <div class="log-clean-section-header">
              <span class="log-clean-section-title">${t('logClean.before')}</span>
              <span class="log-clean-section-meta">
                ${t('logClean.metaBefore', {
                  chars: beforeLen.toLocaleString(),
                  lines: result.totalLines,
                })}
              </span>
            </div>
            <pre class="log-clean-code">${truncatedSnippet(result.originalText)}</pre>
          </div>
          <div class="log-clean-section">
            <div class="log-clean-section-header">
              <span class="log-clean-section-title">${t('logClean.after')}</span>
              <span class="log-clean-section-meta">
                ${t('logClean.metaAfter', {
                  chars: afterLen.toLocaleString(),
                  pct: result.savedPct,
                })}
              </span>
            </div>
            <pre class="log-clean-code">${truncatedSnippet(result.cleanedText)}</pre>
          </div>
        </div>
      </div>
    </div>
  `;
}
