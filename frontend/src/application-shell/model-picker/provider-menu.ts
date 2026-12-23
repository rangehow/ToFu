/** One provider preference menu: floating beside the panel on desktop (with safe-triangle hover intent),
 * inline expandable accordion on narrow viewports so it never clips. Scope owns dismissal, focus and rollback. */
import { createLifecycleScope } from '../../lifecycle';
import { createMenuItem } from '../../ui';
import { PROVIDER_CHECK } from './glyphs';
import {
  computeSubmenuPlacement,
  isPointInRect,
  isPointInSafeTriangle,
  type BoxRect,
  type SubmenuSide,
} from './position';
import {
  formatContextWindow,
  formatPricing,
  formatProviderHealthTooltip,
  formatReasoningEfforts,
} from './row';
import {
  preferredProvider,
  type ChannelKind,
  type ModelPickerPorts,
  type PickerModel,
  type ProviderOption,
} from './types';

export type ProviderMenuOpenMode = 'click' | 'keyboard' | 'hover';

export interface ProviderMenuHooks {
  getPanel?: () => HTMLElement | null;
}

const NARROW_VIEWPORT_BREAKPOINT = 640;

interface ActiveProviderMenu {
  scope: ReturnType<typeof createLifecycleScope>;
  chip: HTMLElement;
  menu: HTMLElement;
  buttons: HTMLButtonElement[];
  mode: ProviderMenuOpenMode;
  inline: boolean;
  side: SubmenuSide;
  returnFocusTo: HTMLElement;
  openedListScrollTop: number;
  clearTriangle?: () => void;
}

function toBoxRect(rect: DOMRect | DOMRectReadOnly): BoxRect {
  return {
    top: rect.top,
    left: rect.left,
    right: rect.right,
    bottom: rect.bottom,
    width: rect.width,
    height: rect.height,
  };
}

export function createProviderMenu(
  ports: ModelPickerPorts,
  select: (model: PickerModel) => void,
  hooks: ProviderMenuHooks = {},
) {
  let current: ActiveProviderMenu | null = null;

  function focusInitial(buttons: HTMLButtonElement[]): void {
    const target = buttons.find(button => button.classList.contains('active') && !button.disabled)
      || buttons.find(button => !button.disabled)
      || buttons[0];
    target?.focus({ preventScroll: true });
  }

  function close(options: { restoreFocus?: boolean } = {}): void {
    const owned = current;
    current = null;
    if (!owned) return;
    owned.clearTriangle?.();
    owned.scope.destroy();
    owned.menu.remove();
    owned.chip.setAttribute('aria-expanded', 'false');
    if (options.restoreFocus) {
      (owned.returnFocusTo.isConnected ? owned.returnFocusTo : owned.chip).focus({ preventScroll: true });
    }
  }

  function open(
    chip: HTMLElement,
    model: PickerModel,
    mode: ProviderMenuOpenMode = 'click',
    returnFocusTo: HTMLElement = chip,
  ): void {
    if (current?.chip === chip) {
      if (current.mode === 'hover' && mode !== 'hover') {
        current.clearTriangle?.();
        current.clearTriangle = undefined;
        current.mode = mode;
        current.returnFocusTo = returnFocusTo;
        focusInitial(current.buttons);
      }
      return;
    }
    close();

    const document = ports.document;
    const scope = createLifecycleScope(ports.window);
    const hostRow = chip.closest<HTMLElement>('.preset-dropdown-item');
    const isNarrow = ports.window.innerWidth <= NARROW_VIEWPORT_BREAKPOINT
      || Boolean(ports.window.matchMedia?.('(pointer: coarse)').matches && ports.window.innerWidth <= 768);
    const inline = Boolean(isNarrow && hostRow);

    const menu = document.createElement('div');
    menu.id = 'psProviderMenu';
    menu.className = inline ? 'ps-dd-provider-menu ps-dd-provider-menu--inline' : 'ps-dd-provider-menu';
    menu.setAttribute('role', 'listbox');
    menu.setAttribute('aria-label', chip.getAttribute('aria-label') || '服务商偏好');

    const state: ActiveProviderMenu = {
      scope,
      chip,
      menu,
      buttons: [],
      mode,
      inline,
      side: 'right',
      returnFocusTo,
      openedListScrollTop: ports.list.scrollTop || 0,
    };
    current = state;

    try {
      const selection = ports.selection();
      const selected = preferredProvider(model, selection);
      const selectedOffering = isCurrentOfferingId(model, selection);
      const translated = (key: string, params?: Record<string, unknown>) => {
        const value = ports.text(key, params);
        return value && value !== key ? value : '';
      };
      const autoLabel = translated('modelPicker.autoProvider') || '自动服务商';
      const freeLabel = translated('modelPicker.freeBadge') || 'Free';
      const paidLabel = translated('modelPicker.paidBadge');
      const exhaustedLabel = translated('modelPicker.quotaExhaustedBadge') || 'Quota';
      const cooledLabel = translated('modelPicker.coolingDownBadge') || 'Cooling';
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

      const matchedOption = selected
        ? ((selectedOffering && options.find(o => o.provider_id === selected && o.offering_id === selectedOffering))
          || options.find(o => o.provider_id === selected))
        : options[0];

      const concreteOptions = options.slice(1);
      const primaryOption = concreteOptions[0];
      const healthyBackup = primaryOption?.health && !primaryOption.health.admissible
        ? concreteOptions.find(o => o !== primaryOption && o.availability !== 'no_route' && !(coordinatorMode && o.is_local_cli) && (!o.health || o.health.admissible))
        : undefined;
      const autoFailoverHint = healthyBackup
        ? (translated('modelPicker.autoFailoverHint', { provider: healthyBackup.provider_name })
          || `Primary exhausted · auto via ${healthyBackup.provider_name}`)
        : '';

      const buttons = options.map(option => {
        const isAuto = option.provider_id === '';
        const cliBlocked = coordinatorMode && Boolean(option.is_local_cli);
        const unavailable = option.availability === 'no_route';
        const blocked = cliBlocked || unavailable;
        const optHealth = !isAuto ? option.health : undefined;
        const optOutage = Boolean(optHealth && !optHealth.admissible);
        const entry = createMenuItem({ id: option.provider_id, label: '' }, document);
        entry.classList.add('ps-dd-provider-menu-item');
        if (isAuto) entry.classList.add('ps-dd-provider-menu-item--auto');
        if (optOutage) entry.classList.add('ps-dd-provider-menu-item--outage');
        entry.setAttribute('role', 'option');
        if (blocked) {
          entry.disabled = true;
          entry.setAttribute('aria-disabled', 'true');
        }
        const active = matchedOption === option;
        entry.classList.toggle('active', active);
        entry.setAttribute('aria-selected', String(active));

        const check = document.createElement('span');
        check.className = 'ps-dd-provider-check';
        check.setAttribute('aria-hidden', 'true');
        if (active) check.innerHTML = PROVIDER_CHECK;

        const dot = document.createElement('span');
        const dotModifier = blocked
          ? ' ps-dd-provider-dot--blocked'
          : optOutage
            ? (optHealth?.status === 'exhausted' ? ' ps-dd-provider-dot--exhausted' : ' ps-dd-provider-dot--cooled')
            : isAuto
              ? ' ps-dd-provider-dot--auto'
              : ' ps-dd-provider-dot--ready';
        dot.className = 'ps-dd-provider-dot' + dotModifier;
        dot.setAttribute('aria-hidden', 'true');

        const main = document.createElement('span');
        main.className = 'ps-dd-provider-main';

        const head = document.createElement('span');
        head.className = 'ps-dd-provider-menu-head';

        const healthTip = formatProviderHealthTooltip(optHealth, translated);
        const label = document.createElement('span');
        label.className = 'ps-dd-provider-menu-label';
        label.textContent = option.provider_name;
        label.title = cliBlocked
          ? coordLabel
          : unavailable
            ? ports.text('mobile.depthNoRoute')
            : healthTip
              ? `${option.provider_name} — ${healthTip}`
              : (isAuto ? (autoFailoverHint || '优先使用 API/订阅直连；无直连时自动走本机 CLI') : option.provider_name);
        head.append(label);

        const channelText = !isAuto && option.channel_kind ? channelLabels[option.channel_kind] : '';
        if (channelText) {
          const chTag = document.createElement('span');
          chTag.className = `ps-dd-model-badge ps-dd-model-badge--channel ps-dd-model-badge--${option.channel_kind}`;
          chTag.textContent = channelText;
          head.append(chTag);
        }
        if (optOutage) {
          const isExhausted = optHealth?.status === 'exhausted';
          const healthTag = document.createElement('span');
          healthTag.className = 'ps-dd-model-badge '
            + (isExhausted ? 'ps-dd-model-badge--exhausted' : 'ps-dd-model-badge--cooled');
          healthTag.textContent = isExhausted ? exhaustedLabel : cooledLabel;
          if (healthTip) healthTag.title = healthTip;
          head.append(healthTag);
        }
        if (option.free_tier) {
          const freeTag = document.createElement('span');
          freeTag.className = 'ps-dd-model-badge ps-dd-model-badge--free';
          freeTag.textContent = freeLabel;
          head.append(freeTag);
        } else if (!isAuto && option.service_tier === 'paid' && paidLabel) {
          const paidTag = document.createElement('span');
          paidTag.className = 'ps-dd-model-badge ps-dd-model-badge--paid';
          paidTag.textContent = paidLabel;
          head.append(paidTag);
        }
        if (unavailable) {
          const notice = document.createElement('span');
          notice.className = 'ps-dd-provider-tag';
          notice.textContent = ' · ' + ports.text('mobile.depthUnavailable');
          notice.title = label.title;
          head.append(notice);
        } else if (cliBlocked) {
          const notice = document.createElement('span');
          notice.className = 'ps-dd-provider-tag';
          notice.textContent = ' · ' + coordLabel;
          notice.title = coordLabel;
          head.append(notice);
        }
        main.append(head);

        if (isAuto && autoFailoverHint) {
          const sub = document.createElement('span');
          sub.className = 'ps-dd-provider-menu-sub ps-dd-provider-menu-sub--warn';
          sub.textContent = autoFailoverHint;
          sub.title = formatProviderHealthTooltip(primaryOption?.health, translated) || autoFailoverHint;
          main.append(sub);
        } else if (!isAuto) {
          const metaParts: string[] = [];
          const ctxText = formatContextWindow(option.context_window);
          if (ctxText) metaParts.push(ctxText);
          if (!option.free_tier && option.pricing && (option.has_actual_pricing || option.service_tier === 'paid')) {
            const priceText = formatPricing(option.pricing);
            if (priceText) metaParts.push(`${priceText}/M`);
          }
          const effortsText = formatReasoningEfforts(option.reasoning_efforts);
          if (effortsText) metaParts.push(effortsText);
          if (metaParts.length > 0) {
            const sub = document.createElement('span');
            sub.className = 'ps-dd-provider-menu-sub';
            sub.textContent = metaParts.join(' · ');
            main.append(sub);
          }
          if (healthTip) {
            const sub = document.createElement('span');
            sub.className = 'ps-dd-provider-menu-sub ps-dd-provider-menu-sub--warn';
            sub.textContent = healthTip;
            sub.title = healthTip;
            main.append(sub);
          }
        }

        entry.append(check, dot, main);
        menu.append(entry);
        if (isAuto && options.length > 1) {
          const sep = document.createElement('div');
          sep.className = 'ps-dd-provider-sep';
          sep.setAttribute('role', 'separator');
          menu.append(sep);
        }
        if (!blocked) {
          scope.listen(entry, 'click', event => {
            event.stopPropagation();
            close();
            select(option.provider_id ? { ...model, ...option } : model);
          });
        }
        return entry;
      });
      state.buttons = buttons;

      if (inline && hostRow) {
        hostRow.insertAdjacentElement('afterend', menu);
        chip.setAttribute('aria-expanded', 'true');
        menu.scrollIntoView?.({ block: 'nearest' });
      } else {
        const tokens = ports.window.getComputedStyle(document.documentElement);
        const gap = parseFloat(tokens.getPropertyValue('--space-1')) || 4;
        const edge = parseFloat(tokens.getPropertyValue('--space-2')) || 8;
        const viewport = { width: ports.window.innerWidth, height: ports.window.innerHeight };
        const anchor = toBoxRect(chip.getBoundingClientRect());
        const panel = hooks.getPanel?.();
        const panelRect = panel ? toBoxRect(panel.getBoundingClientRect()) : null;
        menu.style.maxHeight = `${Math.max(0, Math.floor(viewport.height - edge * 2))}px`;
        menu.style.maxWidth = `${Math.max(0, Math.floor(viewport.width - edge * 2))}px`;
        document.body.append(menu);
        const menuSize = { width: menu.offsetWidth || 220, height: menu.offsetHeight || 120 };
        const placement = computeSubmenuPlacement({
          anchor,
          panelRect,
          menuSize,
          viewport,
          gap,
          edge,
        });
        state.side = placement.side;
        menu.dataset.side = placement.side;
        menu.style.top = `${placement.top}px`;
        menu.style.left = `${placement.left}px`;
        const nextMaxHeight = `${placement.maxHeight}px`;
        const nextMaxWidth = `${placement.maxWidth}px`;
        if (menu.style.maxHeight !== nextMaxHeight) menu.style.maxHeight = nextMaxHeight;
        if (menu.style.maxWidth !== nextMaxWidth) menu.style.maxWidth = nextMaxWidth;
        chip.setAttribute('aria-expanded', 'true');
      }

      if (mode !== 'hover') {
        focusInitial(buttons);
      }

      scope.listen(menu, 'click', event => event.stopPropagation());
      scope.listen(menu, 'pointerenter', () => {
        state.clearTriangle?.();
        state.clearTriangle = undefined;
      });
      scope.listen(menu, 'pointerleave', event => {
        if (state.mode !== 'hover' || state.inline) return;
        const related = (event as PointerEvent).relatedTarget as Node | null;
        if (related && chip.contains(related)) return;
        close();
      });
      scope.listen(document, 'click', event => {
        const target = event.target as Node | null;
        if (target && !menu.contains(target) && !chip.contains(target)) close();
      }, { capture: true });
      scope.listen(document, 'scroll', event => {
        const target = event.target as Node | null;
        if (target && menu.contains(target)) return;
        if (state.inline && target && ports.list.contains(target)) return;
        if (target === ports.list && Math.abs((ports.list.scrollTop || 0) - state.openedListScrollTop) <= 1) {
          return;
        }
        close();
      }, { capture: true });
      scope.listen(ports.window, 'resize', () => close());
      scope.listen(document, 'keydown', event => {
        const key = event as KeyboardEvent;
        if (key.key === 'Escape' || (key.key === 'ArrowLeft' && menu.contains(key.target as Node))) {
          key.preventDefault();
          key.stopPropagation();
          close({ restoreFocus: true });
          return;
        }
        if (key.key === 'Tab') {
          close();
          return;
        }
        if (!menu.contains(key.target as Node) || !['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(key.key)) return;
        key.preventDefault();
        key.stopPropagation();
        state.mode = 'keyboard';
        const enabled = buttons.filter(button => !button.disabled);
        const nav = enabled.length ? enabled : buttons;
        if (!nav.length) return;
        const at = nav.indexOf(document.activeElement as HTMLButtonElement);
        const next = key.key === 'Home'
          ? 0
          : key.key === 'End'
            ? nav.length - 1
            : (at + (key.key === 'ArrowDown' ? 1 : -1) + nav.length) % nav.length;
        nav[next]?.focus({ preventScroll: true });
      }, { capture: true });
    } catch (error) {
      close();
      throw error;
    }
  }

  function toggle(
    chip: HTMLElement,
    model: PickerModel,
    mode: 'click' | 'keyboard' = 'click',
    returnFocusTo: HTMLElement = chip,
  ): void {
    if (current?.chip === chip) {
      if (current.mode === 'hover') {
        open(chip, model, mode, returnFocusTo);
      } else {
        close();
      }
      return;
    }
    open(chip, model, mode, returnFocusTo);
  }

  function handleChipLeave(
    chip: HTMLElement,
    event: { clientX: number; clientY: number; relatedTarget: EventTarget | null },
  ): void {
    const owned = current;
    if (!owned || owned.chip !== chip || owned.mode !== 'hover' || owned.inline) return;
    const related = event.relatedTarget as Node | null;
    if (related && (owned.menu.contains(related) || chip.contains(related))) return;

    const apex = { x: event.clientX, y: event.clientY };
    const menuRect = toBoxRect(owned.menu.getBoundingClientRect());
    const chipRect = toBoxRect(chip.getBoundingClientRect());
    if (menuRect.width === 0 || menuRect.height === 0) {
      close();
      return;
    }

    owned.clearTriangle?.();
    const document = ports.document;
    const onMove = (moveEvent: Event) => {
      if (current !== owned || owned.mode !== 'hover') {
        owned.clearTriangle?.();
        return;
      }
      const pointer = moveEvent as PointerEvent;
      const point = { x: pointer.clientX, y: pointer.clientY };
      if (isPointInRect(point, menuRect, 2) || isPointInRect(point, chipRect, 1)) {
        owned.clearTriangle?.();
        owned.clearTriangle = undefined;
        return;
      }
      if (!isPointInSafeTriangle(point, apex, menuRect, owned.side, 10)) {
        close();
      }
    };
    document.addEventListener('pointermove', onMove, { passive: true });
    owned.clearTriangle = () => document.removeEventListener('pointermove', onMove);
  }

  return {
    open,
    toggle,
    close,
    handleChipLeave,
    isOpen: () => Boolean(current),
    openChip: () => current?.chip ?? null,
  };
}

function isCurrentOfferingId(model: PickerModel, selection: ReturnType<ModelPickerPorts['selection']>): string {
  const ref = selection.modelRef;
  if (!ref?.offering_id) return '';
  if (model.model_id !== selection.modelId) return '';
  if (ref.creator_id && ref.creator_id !== model.creator_id) return '';
  return ref.offering_id;
}
