// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import { t } from '../i18n';
import { launchStudioCard } from './studio-launchpad';

describe('studio-launchpad', () => {
  it('routes office, paper, subscriptions, and prefills deliverables prompt', () => {
    const goToWorkspace = vi.fn();
    const jumpToSetting = vi.fn();
    const textarea = document.createElement('textarea');
    const onInput = vi.fn();
    textarea.addEventListener('input', onInput);

    expect(launchStudioCard('office', { goToWorkspace, jumpToSetting })).toBe(true);
    expect(goToWorkspace).toHaveBeenCalledWith('world');

    expect(launchStudioCard('paper', { goToWorkspace, jumpToSetting })).toBe(true);
    expect(goToWorkspace).toHaveBeenCalledWith('paper');

    expect(launchStudioCard('subscriptions', { goToWorkspace, jumpToSetting })).toBe(true);
    expect(jumpToSetting).toHaveBeenCalledWith('oauth');

    expect(
      launchStudioCard('deliverables', {
        goToWorkspace,
        jumpToSetting,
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

    expect(launchStudioCard('unknown', { goToWorkspace, jumpToSetting })).toBe(false);
  });
});
