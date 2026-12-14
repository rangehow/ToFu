/**
 * Pure declarative lit-html view for the Interactive Files Changed Review Drawer.
 * Zero innerHTML/unsafeHTML: every syntax span and word-diff mark is projected
 * via typed DiffTextSpan models.
 */
import { html, nothing, type TemplateResult } from '../runtime';
import type {
  DiffHunkItem,
  DiffRowModel,
  DiffTextSpan,
} from '../../conversation/presentation/diff-highlight';

export interface DiffFileReviewEntry {
  readonly id: string;
  readonly path: string;
  readonly root?: string;
  readonly action: string;
  readonly turnId?: string;
  readonly additions: number;
  readonly deletions: number;
  readonly items: readonly DiffHunkItem[];
  readonly sourceEl?: HTMLElement | null;
}

export interface DiffReviewDrawerViewProps {
  readonly lang: string;
  readonly files: readonly DiffFileReviewEntry[];
  readonly filteredFiles: readonly DiffFileReviewEntry[];
  readonly filterQuery: string;
  readonly activeFileId: string;
  readonly expandAllContext: boolean;
  readonly copiedPath: string | null;
}

export interface DiffReviewDrawerViewPorts {
  readonly onFilterInput: (value: string) => void;
  readonly onSelectFile: (id: string) => void;
  readonly onCopyPath: (path: string) => void;
  readonly onToggleExpandContext: () => void;
  readonly onJumpToTurn: (entry: DiffFileReviewEntry) => void;
  readonly onClose: () => void;
}

function splitPath(fullPath: string): { name: string; dir: string } {
  const normalized = fullPath.replace(/\\/g, '/');
  const idx = normalized.lastIndexOf('/');
  if (idx === -1) return { name: normalized, dir: '' };
  return { name: normalized.slice(idx + 1), dir: normalized.slice(0, idx) };
}

function renderSpan(span: DiffTextSpan): TemplateResult | string {
  if (span.syntax === 'plain') return span.text;
  return html`<span class=${`bdiff-tok-${span.syntax}`}>${span.text}</span>`;
}

function renderRowSpans(
  spans: readonly DiffTextSpan[],
  wordClass: 'bdiff-word-del' | 'bdiff-word-add' | null,
): TemplateResult[] {
  const out: TemplateResult[] = [];
  let i = 0;
  while (i < spans.length) {
    const span = spans[i];
    if (wordClass && span.changed) {
      const grouped: DiffTextSpan[] = [];
      while (i < spans.length && spans[i].changed) {
        grouped.push(spans[i]);
        i += 1;
      }
      out.push(html`<mark class=${wordClass}>${grouped.map(renderSpan)}</mark>`);
    } else {
      out.push(html`${renderSpan(span)}`);
      i += 1;
    }
  }
  return out;
}

function renderDiffRow(row: DiffRowModel): TemplateResult {
  const sign = row.type === 'del' ? '-' : row.type === 'add' ? '+' : ' ';
  const wordClass = row.type === 'del'
    ? 'bdiff-word-del'
    : row.type === 'add' ? 'bdiff-word-add' : null;
  return html`
    <div class=${`drd-diff-line drd-${row.type}`}>
      <span class="drd-gutter">${row.oldLineNumber ?? ''}</span>
      <span class="drd-gutter">${row.newLineNumber ?? ''}</span>
      <span class="drd-sign">${sign}</span>
      <code class="drd-code">${renderRowSpans(row.spans, wordClass)}</code>
    </div>
  `;
}

function renderHunkItem(item: DiffHunkItem, expandAll: boolean, isZh: boolean): TemplateResult {
  if (item.kind === 'line') return renderDiffRow(item.row);
  const count = item.rows.length;
  const label = isZh
    ? `⋯ ${count} 行未更改代码`
    : `⋯ ${count} unchanged line${count === 1 ? '' : 's'}`;
  return html`
    <details class="bdiff-hunk-fold" ?open=${expandAll}>
      <summary class="ui-disclosure bdiff-hunk-toggle">${label}</summary>
      ${item.rows.map(renderDiffRow)}
    </details>
  `;
}

export function renderDiffReviewDrawerView(
  props: DiffReviewDrawerViewProps,
  ports: DiffReviewDrawerViewPorts,
): TemplateResult {
  const isZh = props.lang === 'zh';
  const totalAdd = props.files.reduce((sum, f) => sum + f.additions, 0);
  const totalDel = props.files.reduce((sum, f) => sum + f.deletions, 0);
  const activeFile = props.filteredFiles.find((f) => f.id === props.activeFileId)
    ?? props.filteredFiles[0]
    ?? null;
  const displayPath = activeFile
    ? (activeFile.root ? `${activeFile.root}:${activeFile.path}` : activeFile.path)
    : '';
  const isCopied = Boolean(activeFile && props.copiedPath === displayPath);

  return html`
    <div class="drd-shell">
      <header class="drd-header">
        <div class="drd-header-title-group">
          <h2 class="drd-title">${isZh ? '变更文件审查' : 'Files Changed Review'}</h2>
          <span class="drd-summary-pill">
            <span>${props.files.length} ${isZh ? '个文件' : (props.files.length === 1 ? 'file' : 'files')}</span>
            ${totalAdd > 0 ? html`<span class="drd-stat-add">+${totalAdd}</span>` : nothing}
            ${totalDel > 0 ? html`<span class="drd-stat-del">-${totalDel}</span>` : nothing}
          </span>
        </div>
        <div class="drd-header-actions">
          <button
            type="button"
            class="drd-btn"
            aria-pressed=${props.expandAllContext ? 'true' : 'false'}
            @click=${() => ports.onToggleExpandContext()}
          >
            ${props.expandAllContext
              ? (isZh ? '折叠上下文' : 'Fold context')
              : (isZh ? '展开全部上下文' : 'Expand context')}
          </button>
          <button
            type="button"
            class="drd-btn"
            aria-label=${isZh ? '关闭审查抽屉' : 'Close review drawer'}
            @click=${() => ports.onClose()}
          >
            ${isZh ? '关闭' : 'Close'}
          </button>
        </div>
      </header>

      <div class="drd-body">
        <aside class="drd-tree" aria-label=${isZh ? '变更文件树' : 'Changed files tree'}>
          <div class="drd-filter-bar">
            <input
              type="text"
              class="drd-filter-input"
              .value=${props.filterQuery}
              placeholder=${isZh ? '筛选文件路径… (/)' : 'Filter file paths… (/)'}
              aria-label=${isZh ? '筛选文件路径' : 'Filter file paths'}
              @input=${(e: Event) => ports.onFilterInput((e.target as HTMLInputElement).value)}
            />
          </div>
          <div class="drd-file-list" role="navigation">
            ${props.filteredFiles.length === 0
              ? html`<div class="drd-empty">${isZh ? '没有匹配的变更文件' : 'No matching changed files'}</div>`
              : props.filteredFiles.map((file) => {
                  const full = file.root ? `${file.root}:${file.path}` : file.path;
                  const { name, dir } = splitPath(full);
                  const selected = activeFile?.id === file.id;
                  return html`
                    <button
                      type="button"
                      class="drd-file-item"
                      data-file-id=${file.id}
                      aria-current=${selected ? 'true' : 'false'}
                      @click=${() => ports.onSelectFile(file.id)}
                    >
                      <span class="drd-file-row-top">
                        <span class="drd-file-name" title=${full}>${name}</span>
                        <span class="drd-action-badge">${file.action || 'edit'}</span>
                      </span>
                      ${dir ? html`<span class="drd-file-dir" title=${dir}>${dir}</span>` : nothing}
                      <span class="drd-file-meta">
                        ${file.additions > 0 ? html`<span class="drd-stat-add">+${file.additions}</span>` : nothing}
                        ${file.deletions > 0 ? html`<span class="drd-stat-del">-${file.deletions}</span>` : nothing}
                        ${file.items.length === 0
                          ? html`<span>${isZh ? '无行内差异' : 'receipt only'}</span>`
                          : nothing}
                      </span>
                    </button>
                  `;
                })}
          </div>
        </aside>

        <section class="drd-stage" aria-label=${isZh ? '差异视图' : 'Diff view'}>
          ${activeFile
            ? html`
                <div class="drd-stage-header">
                  <span class="drd-stage-path" title=${displayPath}>${displayPath}</span>
                  <div class="drd-stage-actions">
                    <button
                      type="button"
                      class="drd-btn"
                      data-drd-action="copy-path"
                      @click=${() => ports.onCopyPath(displayPath)}
                    >
                      ${isCopied
                        ? (isZh ? '已复制路径' : 'Copied')
                        : (isZh ? '复制路径' : 'Copy path')}
                    </button>
                    ${activeFile.sourceEl?.isConnected
                      ? html`
                          <button
                            type="button"
                            class="drd-btn"
                            data-drd-action="jump-turn"
                            @click=${() => ports.onJumpToTurn(activeFile)}
                          >
                            ${isZh ? '定位到对话' : 'Reveal in chat'}
                          </button>
                        `
                      : nothing}
                  </div>
                </div>
                <div class="drd-diff-scroll">
                  ${activeFile.items.length > 0
                    ? html`
                        <div class="drd-diff-table">
                          ${activeFile.items.map((item) => renderHunkItem(item, props.expandAllContext, isZh))}
                        </div>
                      `
                    : html`
                        <div class="drd-empty">
                          ${isZh
                            ? '此文件记录来自变更摘要，无行内 Diff 块可展示。'
                            : 'Recorded in file-change receipt with no inline diff block.'}
                        </div>
                      `}
                </div>
              `
            : html`
                <div class="drd-empty">
                  ${isZh
                    ? '当前对话暂无可审查的文件变更。'
                    : 'No file changes recorded in the active conversation yet.'}
                </div>
              `}
        </section>
      </div>

      <footer class="drd-footer">
        <span>
          <kbd class="drd-kbd">↑</kbd> <kbd class="drd-kbd">↓</kbd> ${isZh ? '切换文件' : 'switch file'} ·
          <kbd class="drd-kbd">/</kbd> ${isZh ? '筛选' : 'filter'} ·
          <kbd class="drd-kbd">c</kbd> ${isZh ? '复制路径' : 'copy path'} ·
          <kbd class="drd-kbd">Esc</kbd> ${isZh ? '关闭' : 'close'}
        </span>
        <span>${isZh ? '词级高亮 · 语法着色' : 'Word-level diff · Syntax highlight'}</span>
      </footer>
    </div>
  `;
}
