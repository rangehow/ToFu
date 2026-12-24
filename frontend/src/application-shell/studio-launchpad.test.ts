// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  clearPendingComposerIntent,
  peekPendingComposerIntent,
} from '../conversation/application/turn-intent';
import { t } from '../i18n';
import { launchStudioCard } from './studio-launchpad';

describe('studio-launchpad', () => {
  afterEach(() => {
    clearPendingComposerIntent(document);
    document.body.innerHTML = '';
  });

  it('routes project, paper, knowledge, and attaches typed deliverables intent without mutating #userInput', () => {
    const goToWorkspace = vi.fn();
    const openProjectModal = vi.fn();
    document.body.innerHTML = '<div class="input-box"><textarea id="userInput"></textarea></div>';
    const textarea = document.getElementById('userInput') as HTMLTextAreaElement;

    expect(launchStudioCard('project', { goToWorkspace, openProjectModal })).toBe(true);
    expect(openProjectModal).toHaveBeenCalledTimes(1);

    expect(launchStudioCard('paper', { goToWorkspace, openProjectModal })).toBe(true);
    expect(goToWorkspace).toHaveBeenCalledWith('paper');

    expect(launchStudioCard('knowledge', { goToWorkspace, openProjectModal })).toBe(true);
    expect(goToWorkspace).toHaveBeenCalledWith('knowledge');

    expect(
      launchStudioCard('deliverables', {
        goToWorkspace,
        openProjectModal,
        getComposer: () => textarea,
        translate: t,
      }),
    ).toBe(true);
    expect(textarea.value).toBe('');
    expect(peekPendingComposerIntent()?.intent).toBe('deliverables.start');

    textarea.value = 'Existing draft';
    expect(launchStudioCard('deliverables', { getComposer: () => textarea })).toBe(true);
    expect(textarea.value).toBe('Existing draft');

    expect(launchStudioCard('unknown', { goToWorkspace, openProjectModal })).toBe(false);
  });
});
