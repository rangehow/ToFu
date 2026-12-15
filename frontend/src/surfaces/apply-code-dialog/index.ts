/** Lazy `lit-html` + native `<dialog>` surface for Apply Code to File (`#applyModal`). */
import { html } from 'lit-html';
import {
  closeLazyDialog,
  ensureLazyDialog,
  openLazyDialog,
} from '../lazy-modal-dialog';

function renderApplyCodeBody() {
  return html`
    <div class="modal apply-modal">
      <h3 data-i18n="applyCode.title">应用代码到文件</h3>
      <label for="applyFilePath" data-i18n="applyCode.pathLabel">目标文件路径（相对项目根目录）</label>
      <input type="text" id="applyFilePath" placeholder="src/main.rs" value="">
      <div class="apply-preview" id="applyPreview"></div>
      <div id="applyStatus"></div>
      <div class="modal-actions">
        <button class="btn btn-secondary" data-tofu-action="closeApplyModal()" data-i18n="common.cancel">取消</button>
        <button class="btn btn-primary" data-tofu-action="confirmApplyCode()" id="applyConfirmBtn" data-i18n="applyCode.writeBtn">写入文件</button>
      </div>
    </div>
  `;
}

export function ensureApplyCodeDialog(onRequestClose: () => void): HTMLDialogElement {
  return ensureLazyDialog({
    id: 'applyModal',
    surfaceId: 'apply-code-dialog',
    owner: 'frontend/src/surfaces/apply-code-dialog/index.ts',
    ariaLabel: 'Apply Code to File',
    renderBody: renderApplyCodeBody,
    onRequestClose,
  });
}

export function openApplyCodeDialog(onRequestClose: () => void): HTMLDialogElement {
  const dialog = ensureApplyCodeDialog(onRequestClose);
  openLazyDialog(dialog);
  return dialog;
}

export function closeApplyCodeDialog(): void {
  const el = document.getElementById('applyModal');
  if (el instanceof HTMLDialogElement) closeLazyDialog(el);
  else el?.classList.remove('open');
}
