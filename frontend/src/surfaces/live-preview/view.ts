/**
 * Pure declarative lit-html view for the Live Browser / Dev-Server Preview Pane (`⌘⇧J`).
 */
import { html, nothing, type TemplateResult } from '../runtime';

export type PreviewViewportPreset = 'desktop' | 'tablet' | 'mobile';

export interface LivePreviewViewProps {
  readonly lang: string;
  readonly url: string;
  readonly urlInput: string;
  readonly viewport: PreviewViewportPreset;
  readonly reloadKey: number;
  readonly presets: readonly { readonly label: string; readonly url: string }[];
  readonly error: string | null;
}

export interface LivePreviewViewPorts {
  readonly onUrlInput: (val: string) => void;
  readonly onNavigate: (url: string) => void;
  readonly onReload: () => void;
  readonly onSelectViewport: (vp: PreviewViewportPreset) => void;
  readonly onSendToAgent: () => void;
  readonly onClose: () => void;
}

function buildReloadPreviewUrl(rawUrl: string, reloadKey: number): string {
  if (!reloadKey || reloadKey <= 0) return rawUrl;
  try {
    const parsed = new URL(rawUrl);
    parsed.searchParams.set('_tofu_r', String(reloadKey));
    return parsed.toString();
  } catch {
    return rawUrl;
  }
}

export function renderLivePreviewView(
  props: LivePreviewViewProps,
  ports: LivePreviewViewPorts,
): TemplateResult {
  const isZh = props.lang === 'zh';

  return html`
    <div class="lp-shell">
      <header class="lp-header">
        <form
          class="lp-url-form"
          @submit=${(e: Event) => {
            e.preventDefault();
            ports.onNavigate(props.urlInput);
          }}
        >
          <button
            type="button"
            class="lp-btn"
            data-lp-action="reload"
            title=${isZh ? '刷新预览 (⌘R)' : 'Reload preview (⌘R)'}
            @click=${() => ports.onReload()}
          >↻</button>
          <input
            type="url"
            class="lp-url-input"
            id="lpUrlInput"
            .value=${props.urlInput}
            placeholder="http://127.0.0.1:5173"
            aria-label=${isZh ? '预览地址 (⌘L)' : 'Preview URL (⌘L)'}
            @input=${(e: Event) => ports.onUrlInput((e.target as HTMLInputElement).value)}
          />
          <button type="submit" class="lp-btn lp-btn--primary" data-lp-action="go">
            ${isZh ? '打开' : 'Go'}
          </button>
        </form>

        <div class="lp-controls">
          <div class="lp-segmented" role="group" aria-label=${isZh ? '视口尺寸' : 'Viewport preset'}>
            <button
              type="button"
              class="lp-btn"
              data-lp-vp="desktop"
              aria-pressed=${props.viewport === 'desktop' ? 'true' : 'false'}
              @click=${() => ports.onSelectViewport('desktop')}
            >${isZh ? '桌面' : 'Desktop'}</button>
            <button
              type="button"
              class="lp-btn"
              data-lp-vp="tablet"
              aria-pressed=${props.viewport === 'tablet' ? 'true' : 'false'}
              @click=${() => ports.onSelectViewport('tablet')}
            >768</button>
            <button
              type="button"
              class="lp-btn"
              data-lp-vp="mobile"
              aria-pressed=${props.viewport === 'mobile' ? 'true' : 'false'}
              @click=${() => ports.onSelectViewport('mobile')}
            >390</button>
          </div>
          ${props.url
            ? html`
                <a class="lp-btn" href=${props.url} target="_blank" rel="noopener noreferrer">
                  ${isZh ? '新窗口' : 'Pop out'}
                </a>
                <button
                  type="button"
                  class="lp-btn lp-btn--primary"
                  data-lp-action="send-to-agent"
                  @click=${() => ports.onSendToAgent()}
                >
                  ${isZh ? '引用到对话' : 'Attach to Agent'}
                </button>
              `
            : nothing}
          <button
            type="button"
            class="lp-btn"
            data-lp-action="close"
            @click=${() => ports.onClose()}
          >${isZh ? '关闭' : 'Close'}</button>
        </div>
      </header>

      <div class="lp-presets">
        <span class="lp-presets-label">${isZh ? '本地开发服务：' : 'Local servers:'}</span>
        ${props.presets.map((p) => html`
          <button
            type="button"
            class="lp-preset-chip"
            data-lp-preset=${p.url}
            aria-pressed=${props.url === p.url ? 'true' : 'false'}
            @click=${() => ports.onNavigate(p.url)}
          >${p.label}</button>
        `)}
      </div>

      ${props.error
        ? html`<div class="lp-error" role="alert">${props.error}</div>`
        : nothing}

      <div class="lp-stage" data-viewport=${props.viewport}>
        ${props.url
          ? html`
              <iframe
                class="lp-frame"
                title=${isZh ? '应用实时预览' : 'Live Application Preview'}
                src=${buildReloadPreviewUrl(props.url, props.reloadKey)}
                sandbox="allow-scripts allow-forms allow-same-origin allow-popups allow-modals"
                referrerpolicy="no-referrer"
              ></iframe>
            `
          : html`
              <div class="lp-empty">
                ${isZh
                  ? '输入本地开发服务器地址（例如 http://127.0.0.1:5173）或点击上方快捷端口开始实时预览。'
                  : 'Enter a local dev server URL (e.g. http://127.0.0.1:5173) or pick a preset above to preview live.'}
              </div>
            `}
      </div>

      <footer class="lp-footer">
        <span>
          <kbd class="lp-kbd">⌘L</kbd> ${isZh ? '地址栏' : 'URL bar'} ·
          <kbd class="lp-kbd">⌘R</kbd> ${isZh ? '刷新' : 'Reload'} ·
          <kbd class="lp-kbd">Esc</kbd> ${isZh ? '关闭' : 'Close'}
        </span>
      </footer>
    </div>
  `;
}
