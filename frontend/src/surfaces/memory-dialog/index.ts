/** Lazy `lit-html` + native `<dialog>` surface for the Memory modal (`#memoryModal`). */
import { html } from 'lit-html';
import {
  closeLazyDialog,
  ensureLazyDialog,
  openLazyDialog,
} from '../lazy-modal-dialog';

function renderMemoryBody() {
  return html`
    <div class="modal memory-modal">
      <div class="memory-modal-header">
        <h3 class="memory-modal-title">Memory</h3>
        <div class="memory-modal-subtitle" data-i18n="memory.title">记忆积累 · AI 自动学习并应用的知识库</div>
        <button class="memory-modal-close" data-tofu-action="closeMemoryModal()" title="关闭" data-i18n-title="common.close">
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>
        </button>
      </div>
      <div class="memory-stats" id="memoryStats"></div>
      <div class="memory-toolbar">
        <div class="memory-tabs">
          <button class="memory-tab active" data-scope="all" data-tofu-action="switchMemoryTab('all')" data-i18n="memory.all">全部</button>
          <button class="memory-tab" data-scope="project" data-tofu-action="switchMemoryTab('project')" data-i18n="memory.project">项目</button>
          <button class="memory-tab" data-scope="global" data-tofu-action="switchMemoryTab('global')" data-i18n="memory.global">全局</button>
          <button class="memory-tab memory-tab-promotable" id="memoryTabPromotable" data-scope="promotable" data-tofu-action="switchMemoryTab('promotable')">
            <span data-i18n="memory.promotable">可晋升 (≥3×)</span>
            <span class="memory-tab-badge" id="memoryPromotableBadge" hidden></span>
          </button>
        </div>
        <div class="memory-search-box">
          <svg class="memory-search-icon" width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round"><circle cx="11" cy="11" r="8"/><line x1="21" y1="21" x2="16.65" y2="16.65"/></svg>
          <input type="text" id="memorySearchInput" placeholder="搜索记忆…" class="memory-search-input" data-tofu-action-input="filterMemoryList(this.value)" data-i18n-placeholder="memory.searchPh">
        </div>
      </div>
      <div class="memory-search-status" id="memorySearchStatus" aria-live="polite" hidden></div>
      <div class="memory-list" id="memoryList">
        <div class="memory-empty">
          <span class="memory-empty-icon"><svg width="32" height="32" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"><path d="M12 5a3 3 0 1 0-5.997.125 4 4 0 0 0-2.526 5.77 4 4 0 0 0 .556 6.588A4 4 0 1 0 12 18Z"/><path d="M12 5a3 3 0 1 1 5.997.125 4 4 0 0 1 2.526 5.77 4 4 0 0 1-.556 6.588A4 4 0 1 1 12 18Z"/><path d="M15 13a4.5 4.5 0 0 1-3 4 4.5 4.5 0 0 1-3-4"/><path d="M12 18v4"/><path d="M8 18l-2 2"/><path d="M16 18l2 2"/></svg></span>
          <div class="memory-empty-title" data-i18n="memory.emptyTitle">还没有积累任何记忆</div>
          <div class="memory-empty-hint" data-i18n-html="memory.emptyHint">AI 在对话中发现有用模式时会自动保存记忆<br>你也可以点击下方「+ 新建」手动添加</div>
        </div>
      </div>
      <div class="memory-add-section" id="memoryAddSection" style="display:none">
        <div class="memory-add-header" data-i18n="memory.createNew">创建新记忆</div>
        <input type="text" id="memoryNewName" placeholder="记忆名称 (短横线命名, e.g. react-hooks-convention)" class="memory-input" data-i18n-placeholder="memory.namePh">
        <input type="text" id="memoryNewDesc" placeholder="简短描述 — 什么时候该使用这条记忆？" class="memory-input" data-i18n-placeholder="memory.descPh">
        <textarea id="memoryNewBody" placeholder="记忆内容（支持 Markdown）…" class="memory-textarea" rows="5" data-i18n-placeholder="memory.bodyPh"></textarea>
        <label class="memory-field-label" for="memoryNewTags" data-i18n="memory.tagsLabel">标签</label>
        <input type="text" id="memoryNewTags" placeholder="例如：react, hooks, 前端" class="memory-input" data-i18n-placeholder="memory.tagsPh">
        <div class="memory-field-hint" data-i18n="memory.tagsHint">逗号分隔的关键词，用于搜索过滤和让 AI 更精准地召回这条记忆（可选）</div>
        <div class="memory-add-row">
          <select id="memoryNewScope" class="memory-select">
            <option value="project" data-i18n="memory.projectScope">项目级</option>
            <option value="global" data-i18n="memory.globalScope">全局</option>
          </select>
          <button class="memory-action-btn memory-btn-on" style="flex:1" data-tofu-action="createMemoryFromModal()" data-i18n="memory.create">创建</button>
        </div>
      </div>
      <div id="memoryModalStatus" class="memory-modal-status"></div>
      <div class="memory-modal-footer">
        <button class="memory-action-btn memory-btn-add" data-tofu-action="toggleMemoryAddForm()">
          <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round"><path d="M12 5v14M5 12h14"/></svg>
          <span data-i18n="memory.new">新建</span>
        </button>
        <button class="memory-action-btn memory-btn-add" data-tofu-action="_openSkillsStoreFromMemory()" title="在 Settings → Skills 中管理技能包（支持搜索、一键安装、文件浏览）" data-i18n-title="memory.openSkillsStore">
          <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><path d="M21 16V8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73l7 4a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16z"/><polyline points="3.27 6.96 12 12.01 20.73 6.96"/><line x1="12" y1="22.08" x2="12" y2="12"/></svg>
          <span data-i18n="memory.openSkillsStore">技能市场</span>
        </button>
        <input type="file" id="memoryInstallInput" accept=".zip,application/zip" style="display:none" data-tofu-action-change="installSkillFromFileInput(this)">
        <div style="flex:1"></div>
        <button class="memory-action-btn memory-btn-on" id="memoryModalToggleBtn" data-tofu-action="toggleMemoryFromModal()" data-i18n="memory.enableMemory">启用 Memory</button>
      </div>
      <div class="memory-drop-overlay" id="memoryDropOverlay">
        <div class="memory-drop-card">
          <svg width="40" height="40" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="7 10 12 15 17 10"/><line x1="12" y1="15" x2="12" y2="3"/></svg>
          <div class="memory-drop-title" data-i18n="memory.dropTitle">松开鼠标以安装技能包</div>
          <div class="memory-drop-hint" data-i18n="memory.dropHint">支持 Claude Skills / OpenClaw / AgentSkills 格式的 .zip</div>
        </div>
      </div>
    </div>
  `;
}

export function openMemoryDialog(onRequestClose: () => void): HTMLDialogElement {
  const dialog = ensureLazyDialog({
    id: 'memoryModal',
    surfaceId: 'memory-dialog',
    owner: 'frontend/src/surfaces/memory-dialog/index.ts',
    className: 'ui-lazy-dialog--memory',
    ariaLabel: 'Memory',
    renderBody: renderMemoryBody,
    onRequestClose,
  });
  openLazyDialog(dialog);
  return dialog;
}

export function closeMemoryDialog(): void {
  const el = document.getElementById('memoryModal');
  if (el instanceof HTMLDialogElement) closeLazyDialog(el);
  else el?.classList.remove('open');
}
