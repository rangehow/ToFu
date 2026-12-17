// Use the same dialog host, translations and card registry as an owner chat.
import { ensureI18nDomains, setLanguage, t } from '../../frontend/src/i18n/index.ts';
import { ensureSettingsModalMounted } from '../../frontend/src/features/settings/modal-mount.ts';
import { filterSettingsTabs } from '../../frontend/src/features/settings/tab-filter.ts';
import { openMemoryDialog, closeMemoryDialog } from '../../frontend/src/surfaces/memory-dialog/index.ts';
import { createToolCardPresentation } from '../../frontend/src/conversation/ui/tool-cards/index.ts';
import { createDesktopControl } from '../../frontend/src/conversation/ui/desktop-control.ts';
import { ensureTemplateMounted } from '../../frontend/src/application-shell/template-mount.ts';

// The real controller sees a local receipt only. No desktop or settings RPC.
export async function mountDesktopControl(lang, loseReceipt) {
  await setLanguage(lang);
  ensureTemplateMounted('mobileSheet', 'mobileSheetTemplate', document);
  const chat = { id: 'fixture', desktopEnabled: true, desktopControlEnabled: true };
  const unexpected = () => { throw new Error('Revoke fixture cannot grant access'); };
  const controller = createDesktopControl({
    document, current: () => chat, eligible: () => false, checkpoint: () => () => true, t,
    confirm: unexpected, create: unexpected, adopt: unexpected,
    patch: async (id, patch) => {
      if (id !== chat.id || patch.desktopControlEnabled !== false) unexpected();
      if (!loseReceipt) return { ok: true };
      loseReceipt = false;
      return null;
    },
    changed() {}, warn() {},
  });
  controller.paint();
  if (loseReceipt) await controller.toggle(true);
}

export async function mountSettings(lang) {
  await setLanguage(lang);
  await ensureI18nDomains('settings');
  ensureSettingsModalMounted();
  const modal = document.getElementById('settingsModal');
  filterSettingsTabs(modal.querySelector('.settings-tabs'), '');
  modal.classList.add('open');
}

export async function mountMemory(lang) {
  await setLanguage(lang);
  openMemoryDialog(closeMemoryDialog);
}

export async function mountPaperProgress(lang) {
  await setLanguage(lang);
  const cards = createToolCardPresentation({
    translate: t,
    markdown: text => text,
    conversationTitle: () => '',
    debugEnabled: () => false,
  });
  const local = (en, zh) => lang === 'en' ? en : zh;
  const result = {
    ok: true, task_id: 'fixture', stage: 'draft', status: 'stage_failed', self_review: true,
    errors: [local('The draft claims a gain without a matched control.', '草稿声称效果提升，但缺少匹配的对照实验。')],
    opening_rationale: local('Lead with the missed target.', '开篇先说明未达标的结果。'),
    title_options: [{
      title: local('When does extra verification help?', '额外核验在什么条件下有效？'),
      support: local('3 of 71 clusters met the target.', '71 个任务簇中仅 3 个达标。'),
      difference: local('Compare clusters instead of the average.', '按任务簇比较，避免只看平均值。'),
      boundary: local('A missed target does not rule out gains elsewhere.', '本次未达标，其他场景下的效果仍未知。'),
    }],
    claims: [{
      strength: 'moderate', fact_ids: ['criterion-trial'],
      claim: local('Extra verification did not meet the preregistered criterion.', '额外核验未达到预注册的有效性标准。'),
      evidence: local('Only 3 of 71 clusters met the criterion.', '仅有 3/71 个任务簇达到标准。'),
    }],
    experiment_requests: [{
      claim: local('Does complete information improve parallel execution?', '补全输入信息后，并行执行能否提高成功率？'),
      comparison: local('Compare serial and parallel runs with matched inputs and budgets.', '固定输入和调用预算，配对比较串行与并行。'),
      metric: local('Success rate and elapsed time.', '任务成功率和端到端耗时。'),
      falsifier: local('No improvement in held-out task success.', '在独立留出的任务上，并行组成功率没有提高。'),
    }],
  };
  const html = cards.renderCardHtml({
    roundNum: 1, toolName: 'research_document', status: 'done',
    toolArgs: JSON.stringify({ task_id: result.task_id }), toolContent: JSON.stringify(result),
  }, { iconHtml: '' });
  document.querySelector('.user-content p').textContent = local('Check the evidence for this draft.', '核对这份稿件的实验证据。');
  const host = document.querySelector('.assistant .conversation-turn-blocks');
  host.innerHTML = html;
  host.querySelector('summary')?.click();
  host.querySelector('.ptool-coord-more summary')?.click();
  // Frame the expanded card inside the scrollable conversation. The fixed
  // mobile composer can otherwise cover the last line of a longer locale.
  await document.fonts.ready;
  host.scrollIntoView({ block: 'center', behavior: 'instant' });
}
