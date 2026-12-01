// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import { t } from '../i18n';
import {
  STUDIO_LAUNCHPAD_CARDS,
  launchStudioCard,
  renderStudioLaunchpadHtml,
} from './studio-launchpad';

describe('studio-launchpad', () => {
  it('renders all four flagship studio launchpad cards with i18n keys and actions', () => {
    const html = renderStudioLaunchpadHtml(t);
    const host = document.createElement('div');
    host.innerHTML = html;
    const buttons = [...host.querySelectorAll<HTMLButtonElement>('[data-studio-card]')];
    expect(buttons.map(b => b.dataset.studioCard)).toEqual(
      STUDIO_LAUNCHPAD_CARDS.map(card => card.id),
    );
    for (const button of buttons) {
      const id = button.dataset.studioCard;
      expect(button.getAttribute('data-tofu-action')).toBe(`launchStudioCard('${id}')`);
      expect(button.querySelector('[data-i18n]')?.textContent?.trim()).toBeTruthy();
    }
  });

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

    expect(launchStudioCard('unknown', { goToWorkspace, jumpToSetting })).toBe(false);
  });
});
