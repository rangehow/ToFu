/** One body-anchored provider menu. Reads current preference on every open; scope owns dismissal, keyboard focus and rollback. */
import { createLifecycleScope } from '../../lifecycle';
import { createMenuItem } from '../../ui';
import { PROVIDER_CHECK } from './glyphs';
import { preferredProvider, type ChannelKind, type ModelPickerPorts, type PickerModel, type ProviderOption } from './types';
export function createProviderMenu(ports: ModelPickerPorts, select: (model: PickerModel) => void) {
  let current: { scope: ReturnType<typeof createLifecycleScope>; chip: HTMLElement; menu: HTMLElement } | null = null;
  function close() {
    const owned = current; current = null;
    if (!owned) return;
    owned.scope.destroy(); owned.menu.remove(); owned.chip.setAttribute('aria-expanded', 'false');
  }
  function toggle(chip: HTMLElement, model: PickerModel) {
    const wasOpen = current?.chip === chip; close(); if (wasOpen) return;
    const document = ports.document, scope = createLifecycleScope(ports.window);
    const menu = document.createElement('div'); menu.id = 'psProviderMenu'; menu.className = 'ps-dd-provider-menu';
    menu.setAttribute('role', 'listbox'); menu.setAttribute('aria-label', chip.getAttribute('aria-label') || '服务商偏好');
    current = { scope, chip, menu };
    try {
      const selected = preferredProvider(model, ports.selection());
      const translated = (key: string) => {
        const value = ports.text(key);
        return value && value !== key ? value : '';
      };
      const autoLabel = translated('modelPicker.autoProvider') || '自动服务商';
      const freeLabel = translated('modelPicker.freeBadge') || 'Free';
      const paidLabel = translated('modelPicker.paidBadge');
      const channelLabels: Record<ChannelKind, string> = {
        api: translated('modelPicker.channelApi'),
        subscription: translated('modelPicker.channelSubscription'),
        local_cli: translated('modelPicker.channelCli'),
      };
      const coordinatorMode = Boolean(ports.isCoordinatorConversation?.());
      const coordLabel = translated('modelPicker.coordinatorNativeOnly') || 'Standard chat only';
      // Deduplicate by (provider_id, service_tier) so one provider with both a
      // free channel and a paid/subscription channel displays each tier clearly
      // without duplicating identical offerings.
      const seen = new Set<string>();
      const options: ProviderOption[] = [
        { provider_id: '', provider_name: autoLabel, offering_id: '', availability: model.availability, free_tier: false, is_local_cli: false },
        ...(model.provider_options || []).filter(option => {
          const dedupKey = `${option.provider_id}::${option.service_tier || (option.free_tier ? 'free' : '')}`;
          if (seen.has(dedupKey)) return false;
          seen.add(dedupKey);
          return true;
        }),
      ];
      const buttons = options.map(option => {
        const cliBlocked = coordinatorMode && Boolean(option.is_local_cli);
        const unavailable = option.availability === 'no_route';
        const blocked = cliBlocked || unavailable;
        const entry = createMenuItem({ id: option.provider_id, label: '' }, document);
        entry.classList.add('ps-dd-provider-menu-item'); entry.setAttribute('role', 'option');
        if (blocked) { entry.disabled = true; entry.setAttribute('aria-disabled', 'true'); }
        const active = option.provider_id === selected
          && (!option.provider_id || options.find(o => o.provider_id === selected) === option);
        entry.classList.toggle('active', active);
        entry.setAttribute('aria-selected', String(active));
        const check = document.createElement('span'); check.className = 'ps-dd-provider-check'; check.setAttribute('aria-hidden', 'true');
        if (active) check.innerHTML = PROVIDER_CHECK;
        const label = document.createElement('span'); label.className = 'ps-dd-provider-menu-label'; label.textContent = option.provider_name;
        label.title = cliBlocked
          ? coordLabel
          : option.availability === 'no_route'
          ? ports.text('mobile.depthNoRoute')
          : (option.provider_id === '' ? '优先使用 API/订阅直连；无直连时自动走本机 CLI' : option.provider_name);
        entry.append(check, label);
        const channelText = option.provider_id && option.channel_kind ? channelLabels[option.channel_kind] : '';
        if (channelText) {
          const chTag = document.createElement('span');
          chTag.className = `ps-dd-model-badge ps-dd-model-badge--channel ps-dd-model-badge--${option.channel_kind}`;
          chTag.textContent = channelText;
          entry.append(chTag);
        }
        if (option.free_tier) {
          const freeTag = document.createElement('span'); freeTag.className = 'ps-dd-model-badge ps-dd-model-badge--free';
          freeTag.textContent = freeLabel;
          entry.append(freeTag);
        } else if (option.provider_id && option.service_tier === 'paid' && paidLabel) {
          const paidTag = document.createElement('span'); paidTag.className = 'ps-dd-model-badge ps-dd-model-badge--paid';
          paidTag.textContent = paidLabel;
          entry.append(paidTag);
        }
        if (option.availability === 'no_route') {
          const notice = document.createElement('span'); notice.className = 'ps-dd-provider-tag';
          notice.textContent = ' · ' + ports.text('mobile.depthUnavailable'); notice.title = label.title;
          entry.append(notice);
        } else if (cliBlocked) {
          const notice = document.createElement('span'); notice.className = 'ps-dd-provider-tag';
          notice.textContent = ' · ' + coordLabel; notice.title = coordLabel;
          entry.append(notice);
        }
        menu.append(entry);
        if (!blocked) {
          scope.listen(entry, 'click', event => { event.stopPropagation(); close(); select(option.provider_id ? { ...model, ...option } : model); });
        }
        return entry;
      });
      document.body.append(menu); chip.setAttribute('aria-expanded', 'true');
      const tokens = ports.window.getComputedStyle(document.documentElement);
      const gap = parseFloat(tokens.getPropertyValue('--space-1')) || 0, edge = parseFloat(tokens.getPropertyValue('--space-2')) || 0;
      menu.style.maxHeight = `${Math.max(0, ports.window.innerHeight - edge * 2)}px`;
      menu.style.maxWidth = `${Math.max(0, ports.window.innerWidth - edge * 2)}px`;
      const rect = chip.getBoundingClientRect(), height = menu.offsetHeight, width = menu.offsetWidth;
      const above = rect.top - height - gap;
      menu.style.top = `${Math.max(edge, Math.min(above >= edge ? above : rect.bottom + gap, ports.window.innerHeight - height - edge))}px`;
      menu.style.left = `${Math.max(edge, Math.min(rect.right - width, ports.window.innerWidth - width - edge))}px`;
      (buttons.find(button => button.classList.contains('active')) || buttons[0])?.focus({ preventScroll: true });
      scope.listen(document, 'click', event => { if (!menu.contains(event.target as Node) && !chip.contains(event.target as Node)) close(); }, { capture: true });
      scope.listen(document, 'scroll', event => { if (!menu.contains(event.target as Node)) close(); }, { capture: true });
      scope.listen(ports.window, 'resize', close);
      scope.listen(document, 'keydown', event => {
        const key = event as KeyboardEvent;
        if (key.key === 'Escape') { key.preventDefault(); key.stopPropagation(); close(); chip.focus(); return; }
        if (!menu.contains(key.target as Node) || !['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(key.key)) return;
        key.preventDefault(); key.stopPropagation();
        const at = buttons.indexOf(document.activeElement as HTMLButtonElement);
        const next = key.key === 'Home' ? 0 : key.key === 'End' ? buttons.length - 1 : (at + (key.key === 'ArrowDown' ? 1 : -1) + buttons.length) % buttons.length;
        buttons[next]?.focus();
      }, { capture: true });
    } catch (error) { close(); throw error; }
  }
  return { close, toggle };
}
