// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import indexShell from '../../../index.html?raw';
import paperWorkspace from './fragments/paper_workspace.html?raw';
import agentModeMobile from './fragments/agent_mode_mobile.html?raw';
import { ensureTemplateMounted } from './template-mount';
import { ensurePaperWorkspaceMounted } from '../features/paper/workspace-mount';
import { createComposerOptionsSheet } from '../composer-options-sheet';
import * as i18n from '../i18n';

const LAZY_CONTAINERS: Array<{ id: string; sampleChildId: string }> = [
  { id: 'mobileSheet', sampleChildId: 'mobileThinkingDepthRange' },
  { id: 'projectBrainOverlay', sampleChildId: 'projectBrainTabs' },
  { id: 'riDrawer', sampleChildId: 'debugContent' },
  { id: 'sysPromptModal', sampleChildId: 'sysPromptEditorArea' },
  { id: 'updateModal', sampleChildId: 'updateModalBody' },
  { id: 'projectModal', sampleChildId: 'projectModalStatus' },
];

function assembledShell(): string {
  return indexShell
    .replace('<!-- APPLICATION_SHELL_FRAGMENT:paper_workspace -->', paperWorkspace)
    .replace('<!-- APPLICATION_SHELL_FRAGMENT:agent_mode_mobile -->', agentModeMobile);
}

afterEach(() => {
  document.body.innerHTML = '';
  vi.restoreAllMocks();
});

describe('ensureTemplateMounted', () => {
  it('keeps all 6 lazy shell containers inert until mount, localizes once, and is idempotent', () => {
    document.body.innerHTML = assembledShell();
    const i18nSpy = vi.spyOn(i18n, '_applyI18n');
    const liveBefore = document.querySelectorAll('*').length;
    // Adjacent live siblings must never be swallowed into a <template>.
    expect(document.getElementById('chatContainer')).not.toBeNull();
    expect(document.getElementById('dropOverlay')).not.toBeNull();
    expect(document.getElementById('scrollToBottomBtn')).not.toBeNull();
    expect(document.getElementById('previewModal')).not.toBeNull();

    for (const { id, sampleChildId } of LAZY_CONTAINERS) {
      const container = document.getElementById(id);
      const templateId = `${id}Template`;
      expect(container, `#${id} wrapper must remain in live DOM`).not.toBeNull();
      expect(container!.querySelectorAll('*').length, `#${id} should only hold its <template>`).toBe(1);
      expect(container!.children[0]?.id).toBe(templateId);
      expect(document.getElementById(sampleChildId), `#${sampleChildId} must stay inert`).toBeNull();

      expect(ensureTemplateMounted(id)).toBe(true);
      expect(document.getElementById(templateId)).toBeNull();
      expect(document.getElementById(sampleChildId), `#${sampleChildId} should mount`).not.toBeNull();
      expect(container!.querySelectorAll('*').length).toBeGreaterThan(10);
      expect(i18nSpy).toHaveBeenCalledWith(container);

      const countAfterFirst = container!.querySelectorAll('*').length;
      expect(ensureTemplateMounted(id)).toBe(false);
      expect(container!.querySelectorAll('*').length).toBe(countAfterFirst);
    }

    expect(i18nSpy).toHaveBeenCalledTimes(LAZY_CONTAINERS.length);
    const liveAfter = document.querySelectorAll('*').length;
    expect(liveAfter - liveBefore).toBeGreaterThan(350);
  });

  it('hydrates #paperModeContainer lazily from the Paper chunk once and idempotently', () => {
    document.body.innerHTML = assembledShell();
    const i18nSpy = vi.spyOn(i18n, '_applyI18n');
    const container = document.getElementById('paperModeContainer');
    expect(container).not.toBeNull();
    expect(container!.childElementCount).toBe(0);
    expect(document.getElementById('paperPdfViewer')).toBeNull();

    expect(ensurePaperWorkspaceMounted(document)).toBe(true);
    expect(document.getElementById('paperPdfViewer')).not.toBeNull();
    expect(container!.querySelectorAll('*').length).toBeGreaterThan(100);
    expect(i18nSpy).toHaveBeenCalledWith(container);

    const countAfterFirst = container!.querySelectorAll('*').length;
    expect(ensurePaperWorkspaceMounted(document)).toBe(false);
    expect(container!.querySelectorAll('*').length).toBe(countAfterFirst);
  });

  it('returns false without error for missing or pre-mounted containers', () => {
    document.body.innerHTML = '<div id="projectModal"><div id="projectModalStatus"></div></div>';
    expect(ensureTemplateMounted('missingModal')).toBe(false);
    expect(ensureTemplateMounted('projectModal')).toBe(false);
    expect(document.getElementById('projectModalStatus')).not.toBeNull();
  });

  it('mounts #mobileSheet before calling refresh when composer options sheet opens', () => {
    document.body.innerHTML = assembledShell();
    expect(document.getElementById('mobileFlow')).toBeNull();
    let sawMobileFlowInRefresh = false;
    const sheet = createComposerOptionsSheet({
      document,
      refresh: () => { sawMobileFlowInRefresh = document.getElementById('mobileFlow') !== null; },
      label: () => 'Options',
    });
    sheet.close();
    expect(document.getElementById('mobileFlow')).toBeNull();
    sheet.toggle();
    expect(sawMobileFlowInRefresh).toBe(true);
    expect(document.getElementById('mobileSheetTemplate')).toBeNull();
    sheet.destroy();
  });
});
