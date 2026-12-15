// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import { t } from '../i18n';
import { launchStudioCard } from './studio-launchpad';

describe('studio-launchpad', () => {
  it('routes project, paper, knowledge, and prefills deliverables prompt', () => {
    const goToWorkspace = vi.fn();
    const openProjectModal = vi.fn();
    const textarea = document.createElement('textarea');
    const onInput = vi.fn();
    textarea.addEventListener('input', onInput);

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
    expect(textarea.value).toBe(t('welcome.studio.deliverablePrompt'));
    expect(onInput).toHaveBeenCalledTimes(1);

    textarea.value = 'Existing draft';
    expect(launchStudioCard('deliverables', { getComposer: () => textarea })).toBe(true);
    expect(textarea.value).toBe('Existing draft');
    expect(onInput).toHaveBeenCalledTimes(1);

    expect(launchStudioCard('unknown', { goToWorkspace, openProjectModal })).toBe(false);
  });
});
