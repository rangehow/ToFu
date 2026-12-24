/** Lazy `lit-html` + native `<dialog>` surface for Browser Extension setup (`#browserExtensionModal`). */
import { html } from 'lit-html';
import {
  closeLazyDialog,
  ensureLazyDialog,
  openLazyDialog,
} from '../lazy-modal-dialog';

function renderBrowserExtensionBody() {
  return html`
    <div class="modal browser-ext-modal">
      <h3 data-i18n="settings.browserConnection">浏览器连接</h3>
      <div class="be-cap">
        <div class="be-cap-head">
          <span class="be-cap-icon"><svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="10"/><line x1="2" y1="12" x2="22" y2="12"/><path d="M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10z"/></svg></span>
          <span class="be-cap-text">
            <strong data-i18n="browserExt.name">浏览器标签页</strong>
            <span class="be-cap-status" id="beBrowserStatus">
              <span class="browser-status-dot disconnected"></span>
              <span class="be-status-text" data-i18n="browserExt.notInstalled">尚未安装</span>
            </span>
          </span>
        </div>
        <p class="be-cap-about" data-i18n="browserExt.about">普通公开网页已由内置浏览器引擎支持；安装此扩展可将你日常 Chrome / Edge 中已登录的账号、当前打开的标签页与 Site Packs 桥接到 Tofu（独立桌面 App 与网页版均可使用）。</p>
        <div class="be-cap-setup" id="beBrowserSetup">
          <p class="be-step" data-i18n="browserExt.download">下载扩展并解压，然后在 Chrome / Edge 里打开扩展管理页 → 开启「开发者模式」→「加载已解压的扩展程序」→ 选择解压出的文件夹。</p>
          <button type="button" class="btn btn-primary btn-sm" id="beExtDownloadBtn" data-i18n="browser.stepDownloadBtn">下载扩展 ZIP</button>
        </div>
        <div class="browser-lna-warning" id="browserLnaWarning" style="display:none">
          <strong data-i18n="browser.lnaTitle">Chrome 142+ 可能反复弹出「访问本地网络设备」</strong>
          <p data-i18n="browser.lnaDesc">从 Chrome 142 起，访问本地网络的网页会逐站弹出权限请求，多标签搜索时需反复点击。扩展无法代为授权，请用以下任一方式关闭提示：</p>
          <p data-i18n-html="browser.lnaFlag"><strong>方式一（最快）</strong>：打开 <code class="copyable-url">chrome://flags/#local-network-access-check</code> → 设为 <strong>Disabled</strong> → 重启 Chrome。</p>
          <p data-i18n-html="browser.lnaPolicy"><strong>方式二（持久）</strong>：放置一个 Chrome 托管策略文件，内容为：</p>
          <code class="copyable-url" id="browserLnaPolicy" data-i18n-title="browser.clickToCopy" style="cursor:pointer;display:block;padding:8px 10px;border-radius:6px;word-break:break-all;border:1px dashed var(--accent)">{ "LocalNetworkAccessAllowedForUrls": ["*"] }</code>
          <p class="browser-lna-path" id="browserLnaPath" style="display:none"></p>
        </div>
      </div>
      <div class="modal-actions">
        <button class="btn btn-primary" data-tofu-action="closeBrowserExtensionModal()" data-i18n="browser.close">关闭</button>
      </div>
    </div>
  `;
}

export function openBrowserExtensionDialog(onRequestClose: () => void): HTMLDialogElement {
  const dialog = ensureLazyDialog({
    id: 'browserExtensionModal',
    surfaceId: 'browser-extension-dialog',
    owner: 'frontend/src/surfaces/browser-extension-dialog/index.ts',
    ariaLabel: 'Browser Extension',
    renderBody: renderBrowserExtensionBody,
    onRequestClose,
  });
  openLazyDialog(dialog);
  return dialog;
}

export function closeBrowserExtensionDialog(): void {
  const el = document.getElementById('browserExtensionModal');
  if (el instanceof HTMLDialogElement) closeLazyDialog(el);
  else el?.classList.remove('open');
}
