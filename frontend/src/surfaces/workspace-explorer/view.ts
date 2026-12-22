/**
 * Pure declarative lit-html view for Workspace Explorer (`⌘P` Files, Code Search,
 * and Auto-Discovered Project Scripts).
 *
 * Zero innerHTML/unsafeHTML. Every match snippet and file line renders safely.
 */
import { html, nothing, type TemplateResult } from '../runtime';
import type {
  WorkbenchFileEntry,
  WorkbenchFileReadResponse,
  WorkbenchScriptEntry,
  WorkbenchSearchFileGroup,
} from '../../api/endpoint-registry/workbench';

export type WorkspaceExplorerTab = 'files' | 'search' | 'scripts';

export interface WorkspaceExplorerViewProps {
  readonly lang: string;
  readonly activeTab: WorkspaceExplorerTab;
  readonly hasWorkspace: boolean;
  readonly workspacePath: string | null;
  // Files tab
  readonly fileQuery: string;
  readonly files: readonly WorkbenchFileEntry[];
  readonly totalFileCount: number;
  readonly filesLoading: boolean;
  readonly activeFileIndex: number;
  // File preview pane
  readonly previewPath: string | null;
  readonly preview: WorkbenchFileReadResponse | null;
  readonly previewLoading: boolean;
  readonly previewError: string | null;
  readonly selectedStartLine: number | null;
  readonly selectedEndLine: number | null;
  // Code search tab
  readonly searchQuery: string;
  readonly searchCaseSensitive: boolean;
  readonly searchRegex: boolean;
  readonly searchGlob: string;
  readonly searchResults: readonly WorkbenchSearchFileGroup[];
  readonly searchTotalMatches: number;
  readonly searchTruncated: boolean;
  readonly searchLoading: boolean;
  // Scripts tab
  readonly scripts: readonly WorkbenchScriptEntry[];
  readonly scriptsLoading: boolean;
  readonly scriptFilter: string;
  readonly error: string | null;
}

export interface WorkspaceExplorerViewPorts {
  readonly onSelectTab: (tab: WorkspaceExplorerTab) => void;
  readonly onFileQueryInput: (q: string) => void;
  readonly onSelectFileIndex: (idx: number) => void;
  readonly onAttachFileMention: (path: string) => void;
  readonly onClickPreviewLine: (lineNo: number, shiftKey: boolean) => void;
  readonly onQuoteSelectedLines: () => void;
  readonly onSearchQueryInput: (q: string) => void;
  readonly onSearchGlobInput: (g: string) => void;
  readonly onToggleCaseSensitive: () => void;
  readonly onToggleRegex: () => void;
  readonly onRunSearch: () => void;
  readonly onOpenSearchMatch: (path: string, lineNo: number) => void;
  readonly onScriptFilterInput: (q: string) => void;
  readonly onRunScript: (script: WorkbenchScriptEntry) => void;
  readonly onClose: () => void;
}

function renderPreviewPane(
  props: WorkspaceExplorerViewProps,
  ports: WorkspaceExplorerViewPorts,
  isZh: boolean,
): TemplateResult {
  if (!props.previewPath) {
    return html`
      <div class="we-empty">
        ${isZh ? '选择任意文件以预览内容，点击行号可引用代码片段到输入框。' : 'Select a file to preview. Click line numbers to quote exact lines into the composer.'}
      </div>
    `;
  }
  if (props.previewLoading) {
    return html`<div class="we-empty">${isZh ? '正在读取文件…' : 'Loading file…'}</div>`;
  }
  if (props.previewError) {
    return html`<div class="we-empty we-empty--err">${props.previewError}</div>`;
  }
  const preview = props.preview;
  if (!preview) {
    return html`<div class="we-empty">${isZh ? '暂无预览' : 'No preview'}</div>`;
  }
  const hasSelection = props.selectedStartLine !== null;
  const selStart = props.selectedStartLine ?? 1;
  const selEnd = props.selectedEndLine ?? selStart;
  const minLine = Math.min(selStart, selEnd);
  const maxLine = Math.max(selStart, selEnd);
  const lines = preview.content ? preview.content.split('\n') : [];

  return html`
    <div class="we-preview-head">
      <span class="we-preview-path" title=${preview.path}>${preview.path}</span>
      <div class="we-preview-actions">
        ${hasSelection
          ? html`
              <button
                type="button"
                class="we-btn we-btn--primary"
                data-we-action="quote-lines"
                @click=${() => ports.onQuoteSelectedLines()}
              >
                ${isZh ? `引用 L${minLine}–L${maxLine}` : `Quote L${minLine}–L${maxLine}`}
              </button>
            `
          : nothing}
        <button
          type="button"
          class="we-btn"
          data-we-action="attach-file"
          @click=${() => ports.onAttachFileMention(preview.path)}
        >
          ${isZh ? '附带 @文件' : 'Attach @file'}
        </button>
      </div>
    </div>
    <div class="we-preview-body">
      ${preview.isBinary
        ? html`<div class="we-empty">${isZh ? '二进制文件无法文本预览。' : 'Binary file cannot be previewed as text.'}</div>`
        : preview.truncated
          ? html`<div class="we-empty">${isZh ? '文件超过 512 KiB 预览上限。' : 'File exceeds 512 KiB inline preview limit.'}</div>`
          : html`
              <div class="we-code-lines">
                ${lines.map((lineText, idx) => {
                  const ln = preview.startLine + idx;
                  const selected = hasSelection && ln >= minLine && ln <= maxLine;
                  return html`
                    <div
                      class=${`we-code-line ${selected ? 'we-code-line--selected' : ''}`}
                      data-line=${ln}
                    >
                      <button
                        type="button"
                        class="we-line-num"
                        @click=${(e: MouseEvent) => ports.onClickPreviewLine(ln, e.shiftKey)}
                      >${ln}</button>
                      <code class="we-line-code">${lineText}</code>
                    </div>
                  `;
                })}
              </div>
            `}
    </div>
  `;
}

export function renderWorkspaceExplorerView(
  props: WorkspaceExplorerViewProps,
  ports: WorkspaceExplorerViewPorts,
): TemplateResult {
  const isZh = props.lang === 'zh';
  const filteredScripts = props.scriptFilter.trim()
    ? props.scripts.filter((s) => {
        const q = props.scriptFilter.trim().toLowerCase();
        return `${s.name} ${s.command} ${s.source} ${s.category} ${s.description ?? ''}`.toLowerCase().includes(q);
      })
    : props.scripts;

  return html`
    <div class="we-shell">
      <header class="we-header">
        <div class="we-tabs" role="tablist" aria-label=${isZh ? '工作区导航' : 'Workspace navigation'}>
          <button
            type="button"
            role="tab"
            class="we-tab"
            data-we-tab="files"
            aria-selected=${props.activeTab === 'files' ? 'true' : 'false'}
            @click=${() => ports.onSelectTab('files')}
          >
            ${isZh ? '文件速选' : 'Files'}
            ${props.totalFileCount > 0 ? html`<span class="we-pill">${props.totalFileCount}</span>` : nothing}
          </button>
          <button
            type="button"
            role="tab"
            class="we-tab"
            data-we-tab="search"
            aria-selected=${props.activeTab === 'search' ? 'true' : 'false'}
            @click=${() => ports.onSelectTab('search')}
          >
            ${isZh ? '代码检索' : 'Code Search'}
          </button>
          <button
            type="button"
            role="tab"
            class="we-tab"
            data-we-tab="scripts"
            aria-selected=${props.activeTab === 'scripts' ? 'true' : 'false'}
            @click=${() => ports.onSelectTab('scripts')}
          >
            ${isZh ? '项目脚本' : 'Scripts'}
            ${props.scripts.length > 0 ? html`<span class="we-pill">${props.scripts.length}</span>` : nothing}
          </button>
        </div>
        <div class="we-header-right">
          ${props.workspacePath
            ? html`<span class="we-ws-path" title=${props.workspacePath}>${props.workspacePath}</span>`
            : nothing}
          <button type="button" class="we-btn" @click=${() => ports.onClose()}>
            ${isZh ? '关闭' : 'Close'}
          </button>
        </div>
      </header>

      ${!props.hasWorkspace && !props.filesLoading && !props.scriptsLoading
        ? html`
            <div class="we-empty we-empty--full">
              ${isZh
                ? '当前对话尚未关联本地工作区。请先点击输入框左侧的“关联项目”按钮绑定目录。'
                : 'No workspace directory is attached to this conversation yet. Attach a project folder first.'}
            </div>
          `
        : props.activeTab === 'scripts'
          ? html`
              <div class="we-scripts-pane">
                <div class="we-search-row">
                  <input
                    type="text"
                    class="we-input"
                    data-we-script-filter
                    .value=${props.scriptFilter}
                    placeholder=${isZh ? '筛选脚本（支持 t3.json / tofu.toolchains.json / package.json / Makefile / Cargo.toml）…' : 'Filter scripts (t3.json / tofu.toolchains.json / package.json / Makefile / Cargo.toml)…'}
                    @input=${(e: Event) => ports.onScriptFilterInput((e.target as HTMLInputElement).value)}
                  />
                </div>
                <div class="we-scripts-list">
                  ${props.scriptsLoading
                    ? html`<div class="we-empty">${isZh ? '正在扫描项目脚本…' : 'Discovering project scripts…'}</div>`
                    : filteredScripts.length === 0
                      ? html`<div class="we-empty">${isZh ? '未发现可运行脚本。' : 'No runnable scripts found.'}</div>`
                      : filteredScripts.map((script) => html`
                          <div class="we-script-row" data-script-id=${script.id}>
                            <div class="we-script-meta">
                              <div class="we-script-top">
                                <span class="we-script-name">${script.name}</span>
                                <span class="we-cat-badge" data-cat=${script.category}>${script.category}</span>
                                <span class="we-source-badge">${script.source}</span>
                              </div>
                              <code class="we-script-cmd">${script.command}</code>
                              ${script.description
                                ? html`<span class="we-script-desc">${script.description}</span>`
                                : nothing}
                            </div>
                            <button
                              type="button"
                              class="we-btn we-btn--primary"
                              data-we-action="run-script"
                              @click=${() => ports.onRunScript(script)}
                            >
                              ${isZh ? '在终端运行' : 'Run in Terminal'}
                            </button>
                          </div>
                        `)}
                </div>
              </div>
            `
          : html`
              <div class="we-split">
                <aside class="we-left">
                  ${props.activeTab === 'files'
                    ? html`
                        <div class="we-search-row">
                          <input
                            type="text"
                            class="we-input"
                            id="weFileInput"
                            .value=${props.fileQuery}
                            placeholder=${isZh ? '输入文件名或路径模糊匹配…' : 'Fuzzy match file name or path…'}
                            aria-label=${isZh ? '筛选工作区文件' : 'Filter workspace files'}
                            @input=${(e: Event) => ports.onFileQueryInput((e.target as HTMLInputElement).value)}
                          />
                        </div>
                        <div class="we-list" role="listbox">
                          ${props.filesLoading
                            ? html`<div class="we-empty">${isZh ? '正在检索文件…' : 'Loading files…'}</div>`
                            : props.files.length === 0
                              ? html`<div class="we-empty">${isZh ? '无匹配文件' : 'No matching files'}</div>`
                              : props.files.map((f, idx) => html`
                                  <button
                                    type="button"
                                    role="option"
                                    class="we-file-row"
                                    data-file-path=${f.path}
                                    aria-selected=${idx === props.activeFileIndex ? 'true' : 'false'}
                                    @click=${() => ports.onSelectFileIndex(idx)}
                                    @dblclick=${() => ports.onAttachFileMention(f.path)}
                                  >
                                    <span class="we-file-name">${f.name}</span>
                                    ${f.dir ? html`<span class="we-file-dir">${f.dir}</span>` : nothing}
                                  </button>
                                `)}
                        </div>
                      `
                    : html`
                        <form
                          class="we-search-form"
                          @submit=${(e: Event) => {
                            e.preventDefault();
                            ports.onRunSearch();
                          }}
                        >
                          <div class="we-search-row">
                            <input
                              type="text"
                              class="we-input"
                              id="weSearchInput"
                              .value=${props.searchQuery}
                              placeholder=${isZh ? '在工作区代码中搜索… (Enter)' : 'Search across workspace code… (Enter)'}
                              aria-label=${isZh ? '工作区代码搜索' : 'Search workspace code'}
                              @input=${(e: Event) => ports.onSearchQueryInput((e.target as HTMLInputElement).value)}
                            />
                            <button type="submit" class="we-btn we-btn--primary" data-we-action="run-search">
                              ${isZh ? '搜索' : 'Search'}
                            </button>
                          </div>
                          <div class="we-search-opts">
                            <button
                              type="button"
                              class="we-btn"
                              aria-pressed=${props.searchCaseSensitive ? 'true' : 'false'}
                              @click=${() => ports.onToggleCaseSensitive()}
                            >Aa</button>
                            <button
                              type="button"
                              class="we-btn"
                              aria-pressed=${props.searchRegex ? 'true' : 'false'}
                              @click=${() => ports.onToggleRegex()}
                            >.*</button>
                            <input
                              type="text"
                              class="we-input we-input--glob"
                              .value=${props.searchGlob}
                              placeholder=${isZh ? '路径过滤（如 *.ts）' : 'Path filter (e.g. *.ts)'}
                              @input=${(e: Event) => ports.onSearchGlobInput((e.target as HTMLInputElement).value)}
                            />
                          </div>
                        </form>
                        <div class="we-list">
                          ${props.searchLoading
                            ? html`<div class="we-empty">${isZh ? '正在检索代码…' : 'Searching code…'}</div>`
                            : props.searchResults.length === 0
                              ? html`<div class="we-empty">${props.searchQuery.trim() ? (isZh ? '无匹配结果' : 'No matches found') : (isZh ? '输入关键词并回车开始检索' : 'Enter a query and press Enter to search')}</div>`
                              : html`
                                  <div class="we-search-meta">
                                    ${isZh
                                      ? `共 ${props.searchTotalMatches} 处匹配（${props.searchResults.length} 个文件）${props.searchTruncated ? ' · 已截断' : ''}`
                                      : `${props.searchTotalMatches} matches across ${props.searchResults.length} files${props.searchTruncated ? ' · truncated' : ''}`}
                                  </div>
                                  ${props.searchResults.map((group) => html`
                                    <div class="we-search-group">
                                      <div class="we-search-file">${group.path}</div>
                                      ${group.matches.map((m) => html`
                                        <button
                                          type="button"
                                          class="we-match-row"
                                          data-match-path=${group.path}
                                          data-match-line=${m.line}
                                          @click=${() => ports.onOpenSearchMatch(group.path, m.line)}
                                        >
                                          <span class="we-match-line">L${m.line}</span>
                                          <code class="we-match-text">${m.text.trim()}</code>
                                        </button>
                                      `)}
                                    </div>
                                  `)}
                                `}
                        </div>
                      `}
                </aside>
                <section class="we-preview" aria-label=${isZh ? '文件预览' : 'File preview'}>
                  ${renderPreviewPane(props, ports, isZh)}
                </section>
              </div>
            `}

      <footer class="we-footer">
        <span>
          <kbd class="we-kbd">↑</kbd>/<kbd class="we-kbd">↓</kbd> ${isZh ? '选择' : 'Navigate'} ·
          <kbd class="we-kbd">Enter</kbd> ${isZh ? '附带 @文件' : 'Attach @file'} ·
          <kbd class="we-kbd">Shift+Click</kbd> ${isZh ? '多行引用' : 'Range quote'} ·
          <kbd class="we-kbd">Esc</kbd> ${isZh ? '关闭' : 'Close'}
        </span>
      </footer>
    </div>
  `;
}
