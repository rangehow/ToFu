/** Lazy `lit-html` + native `<dialog>` surface for My Day (`#dailyReportModal`). */
import { html } from 'lit-html';
import {
  closeLazyDialog,
  ensureLazyDialog,
  openLazyDialog,
} from '../lazy-modal-dialog';

function renderMyDayBody() {
  return html`
    <div class="modal myday-modal">
      <div class="myday-main">
        <div class="myday-header">
          <div class="myday-header-top">
            <div class="myday-title-area">
              <div class="myday-tofu-face" aria-hidden="true">
                <svg width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M9 11l3 3L22 4"/><path d="M21 12v7a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h11"/></svg>
              </div>
              <div>
                <h2 class="myday-title" id="mydayTitle" data-i18n="myday.title">我的一天</h2>
                <p class="myday-subtitle" id="mydaySubtitle"></p>
              </div>
            </div>
            <div class="myday-header-actions">
              <button class="myday-refresh-btn" id="mydayRefreshBtn" data-tofu-action="_mydayRefresh()" data-i18n-title="myday.refresh" title="刷新">
                <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M23 4v6h-6"/><path d="M1 20v-6h6"/><path d="M3.51 9a9 9 0 0 1 14.85-3.36L23 10M1 14l4.64 4.36A9 9 0 0 0 20.49 15"/></svg>
              </button>
              <button class="myday-close" data-tofu-action="closeDailyReport()" data-i18n-title="myday.close" title="关闭">
                <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>
              </button>
            </div>
          </div>
          <div class="myday-progress" id="mydayProgress"></div>
        </div>
        <div class="myday-tasks-scroll" id="mydayTasksScroll">
          <div id="mydayTokenCosts"></div>
          <div class="myday-tasks" id="mydayTasks"></div>
        </div>
        <div class="myday-stats-bar" id="mydayStatsBar"></div>
      </div>
      <div class="myday-sidebar">
        <div class="myday-cal-header" id="mydayCalHeader"></div>
        <div class="myday-cal-grid" id="mydayCalGrid"></div>
        <div class="myday-cal-legend">
          <span class="cal-legend-item"><span class="cal-dot done"></span><span data-i18n="myday.done">完成</span></span>
          <span class="cal-legend-item"><span class="cal-dot convs"></span><span data-i18n="myday.legendConvs">有对话</span></span>
        </div>
        <div class="myday-cal-info" id="mydayCalInfo"></div>
      </div>
    </div>
  `;
}

export function openMyDayDialog(onRequestClose: () => void): HTMLDialogElement {
  const dialog = ensureLazyDialog({
    id: 'dailyReportModal',
    surfaceId: 'myday-dialog',
    owner: 'frontend/src/surfaces/myday-dialog/index.ts',
    className: 'ui-lazy-dialog--myday',
    ariaLabel: 'My Day',
    renderBody: renderMyDayBody,
    onRequestClose,
  });
  openLazyDialog(dialog);
  return dialog;
}

export function closeMyDayDialog(): void {
  const el = document.getElementById('dailyReportModal');
  if (el instanceof HTMLDialogElement) closeLazyDialog(el);
  else el?.classList.remove('open');
}
