// @vitest-environment jsdom
/**
 * Contract tests for declarative `lit-html` tofu-ui primitives (`ui/lit.ts`).
 */
import { describe, expect, it, vi } from 'vitest';
import { render } from 'lit-html';
import {
  uiAlertTpl,
  uiBadgeTpl,
  uiButtonTpl,
  uiEmptyStateTpl,
  uiSpinnerTpl,
} from './lit';

describe('ui/lit declarative kit helpers', () => {
  it('renders uiButtonTpl with exact .ui-btn classes and click handler', () => {
    const host = document.createElement('div');
    const onClick = vi.fn();
    render(uiButtonTpl({ label: 'Apply', variant: 'primary', size: 'sm', onClick }), host);
    const btn = host.querySelector('button');
    expect(btn?.className).toBe('ui-btn ui-btn--primary ui-btn--sm');
    expect(btn?.textContent?.trim()).toBe('Apply');
    btn?.click();
    expect(onClick).toHaveBeenCalledTimes(1);
  });

  it('renders uiBadgeTpl variants cleanly', () => {
    const host = document.createElement('div');
    render(uiBadgeTpl({ label: 'Ready', variant: 'success' }), host);
    const badge = host.querySelector('span');
    expect(badge?.className).toBe('ui-badge ui-badge--success');
    expect(badge?.textContent).toBe('Ready');
  });

  it('renders uiAlertTpl with role=alert for error and working dismiss button', () => {
    const host = document.createElement('div');
    const onDismiss = vi.fn();
    render(uiAlertTpl({
      variant: 'error',
      title: 'Connection lost',
      body: 'Retrying automatically.',
      dismissible: true,
      dismissLabel: 'Close',
      onDismiss,
    }), host);
    const alert = host.querySelector('.ui-alert');
    expect(alert?.getAttribute('role')).toBe('alert');
    expect(alert?.classList.contains('ui-alert--error')).toBe(true);
    const dismiss = host.querySelector<HTMLButtonElement>('.ui-alert__dismiss');
    expect(dismiss?.getAttribute('aria-label')).toBe('Close');
    dismiss?.click();
    expect(onDismiss).toHaveBeenCalledTimes(1);
  });

  it('renders uiEmptyStateTpl and uiSpinnerTpl with matching kit classes', () => {
    const host = document.createElement('div');
    const onAction = vi.fn();
    render(uiEmptyStateTpl({
      title: 'No matches',
      description: 'Try another query.',
      action: { label: 'Clear filter', variant: 'ghost', onClick: onAction },
    }), host);
    expect(host.querySelector('.ui-empty__title')?.textContent).toBe('No matches');
    expect(host.querySelector('.ui-empty__description')?.textContent).toBe('Try another query.');
    host.querySelector<HTMLButtonElement>('.ui-empty__action button')?.click();
    expect(onAction).toHaveBeenCalledTimes(1);

    const spinHost = document.createElement('div');
    render(uiSpinnerTpl({ size: 'sm', label: 'Syncing' }), spinHost);
    const spinner = spinHost.querySelector('.ui-spinner');
    expect(spinner?.classList.contains('ui-spinner--sm')).toBe(true);
    expect(spinner?.getAttribute('role')).toBe('status');
    expect(spinner?.getAttribute('aria-label')).toBe('Syncing');
  });
});
