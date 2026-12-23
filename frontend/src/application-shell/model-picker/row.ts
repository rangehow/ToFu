/** Model row presentation. Native menu/button factories own controls; routing selection and current preference are explicit ports. */
import { createButton } from '../../ui';
import {
  isCurrentModel,
  isExternalCliOnlyModel,
  preferredProvider,
  type ModelPickerPorts,
  type PickerGroupMode,
  type PickerModel,
  type PickerPricing,
  type PickerSelection,
  type ProviderHealthSummary,
} from './types';
import { CAP_THINKING, CAP_VISION, PROVIDER_ARROW, PROVIDER_CHECK } from './glyphs';
import type { ModelPickerFilter, SearchRow } from './filter';

export interface ModelRowView {
  model: PickerModel;
  element: HTMLElement;
  choose: HTMLButtonElement;
  chip?: HTMLButtonElement;
  chipLabel?: HTMLElement;
  refresh(selection?: PickerSelection): void;
}

export interface RowProviderHandlers {
  toggle(chip: HTMLElement, model: PickerModel): void;
  hover?(chip: HTMLElement, model: PickerModel): void;
  leave?(chip: HTMLElement, event: PointerEvent): void;
}

export function formatContextWindow(tokens?: number): string {
  if (typeof tokens !== 'number' || !Number.isFinite(tokens) || tokens <= 0) return '';
  if (tokens >= 990_000) {
    const millions = tokens % 1_048_576 === 0 ? tokens / 1_048_576 : tokens / 1_000_000;
    const rounded = Math.round(millions);
    if (millions >= 10 || Math.abs(millions - rounded) < 0.08) return `${rounded}M`;
    return `${millions.toFixed(1).replace(/\.0$/, '')}M`;
  }
  if (tokens >= 1_000) {
    const thousands = tokens % 1_024 === 0 ? tokens / 1_024 : Math.round(tokens / 1_000);
    return `${thousands}K`;
  }
  return String(Math.round(tokens));
}

function formatPriceNumber(value: number): string {
  if (value === 0) return '0';
  if (value >= 10) return value.toFixed(1).replace(/\.0$/, '');
  if (value >= 1) return value.toFixed(2).replace(/\.?0+$/, '');
  return value.toFixed(3).replace(/\.?0+$/, '');
}

export function formatPricing(pricing?: PickerPricing): string {
  if (!pricing) return '';
  const symbol = pricing.currency === 'CNY' ? '¥' : '$';
  return `${symbol}${formatPriceNumber(pricing.input)}/${symbol}${formatPriceNumber(pricing.output)}`;
}

export function formatReasoningEfforts(efforts?: readonly string[]): string {
  if (!efforts || efforts.length < 2) return '';
  const visible = efforts.filter(item => item !== 'none' && item !== 'off');
  if (visible.length < 2) return '';
  return `${visible[0]}–${visible[visible.length - 1]}`;
}

export function formatHealthResetTime(epochMs?: number | null): string {
  if (typeof epochMs !== 'number' || !Number.isFinite(epochMs) || epochMs <= 0) return '';
  const date = new Date(epochMs);
  if (Number.isNaN(date.getTime())) return '';
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

export function formatProviderHealthTooltip(
  health: ProviderHealthSummary | undefined,
  translate: (key: string, params?: Record<string, unknown>) => string,
): string {
  if (!health || health.admissible) return '';
  const badge = health.status === 'exhausted'
    ? (translate('modelPicker.quotaExhaustedBadge') || 'Quota')
    : (translate('modelPicker.coolingDownBadge') || 'Cooling');
  const parts: string[] = [badge];
  const resetStr = formatHealthResetTime(health.cooled_until_ms);
  if (resetStr) {
    parts.push(translate('modelPicker.resetAt', { time: resetStr }) || `Resets ${resetStr}`);
  }
  if (health.detail) parts.push(health.detail);
  return parts.join(' · ');
}

function searchVariants(raw: string): string {
  if (!raw) return '';
  const spaced = raw.replace(/[-_/:]+/g, ' ');
  const dotSpaced = raw.replace(/[-_./:]+/g, ' ');
  const compact = raw.replace(/[-_./:\s]+/g, '');
  return `${raw} ${spaced} ${dotSpaced} ${compact}`;
}

export function renderModelRow(
  model: PickerModel,
  section: string,
  options: { id?: string; sub?: boolean; rawId?: boolean; extraSearch?: string; groupMode?: PickerGroupMode },
  ports: ModelPickerPorts,
  filter: ModelPickerFilter,
  views: ModelRowView[],
  select: (model: PickerModel) => void,
  provider: RowProviderHandlers | ((chip: HTMLElement, model: PickerModel) => void),
): SearchRow {
  const handlers: RowProviderHandlers = typeof provider === 'function' ? { toggle: provider } : provider;
  const document = ports.document, row = document.createElement('div');
  const byProvider = options.groupMode === 'by_provider';
  row.className = 'preset-dropdown-item' + (options.sub ? ' ps-dd-sub-item' : '');
  if (options.id) row.id = options.id;
  row.setAttribute('role', 'option');
  row.setAttribute('aria-selected', 'false');
  row.dataset.value = model.model_id; row.dataset.section = section;
  row.dataset.routeKey = [
    model.external_runtime
      ? `${model.external_runtime.runtime}:${model.external_runtime.subscription}`
      : (model.pinned_provider_id || model.provider_id || 'auto'),
    model.creator_id || '', model.offering_id || '', model.model_id,
  ].join('::');
  /* The Model's registered name beats the pricing-era label: two Models can
   * share one pricing name (DeepSeek V4 Flash vs V4.1), and the pricing table
   * is keyed on ids the model registry may spell differently. A registry row
   * that merely echoes its own id declares no name and keeps the fallback. */
  const declared = model.display_name && model.display_name !== model.model_id
    ? model.display_name : '';
  const label = options.rawId
    ? model.model_id
    : (declared || ports.shortName(model.model_id));
  const coordinatorCliBlocked = Boolean(ports.isCoordinatorConversation?.()) && isExternalCliOnlyModel(model);
  const disabled = model.availability === 'no_route' || coordinatorCliBlocked;
  if (disabled) {
    row.classList.add('is-disabled');
    row.setAttribute('aria-disabled', 'true');
  }
  const choose = createButton({ label: '', variant: 'ghost', size: 'sm', disabled }, document);
  choose.classList.add('ps-dd-model-choice'); choose.removeAttribute('role'); choose.tabIndex = 0;
  const icon = document.createElement('span'); icon.className = 'ps-dd-icon'; icon.setAttribute('aria-hidden', 'true');
  icon.innerHTML = ports.icon(ports.brand(model), 15) || '✦';
  const name = document.createElement('span'); name.className = 'ps-dd-label'; name.textContent = label;
  name.title = declared && declared !== model.model_id ? `${label} (${model.model_id})` : model.model_id;
  choose.append(icon, name);

  const translated = (key: string, params?: Record<string, unknown>) => {
    const value = ports.text(key, params);
    return value && value !== key ? value : '';
  };
  const badgeText = (key: string, fallback: string) => translated(key) || fallback;
  const freeLabel = badgeText('modelPicker.freeBadge', 'Free');
  const upstreamLabel = badgeText('modelPicker.upstreamBadge', 'Upstream');
  const unregLabel = badgeText('modelPicker.unregisteredBadge', 'Unregistered');
  const exhaustedLabel = badgeText('modelPicker.quotaExhaustedBadge', 'Quota');
  const cooledLabel = badgeText('modelPicker.coolingDownBadge', 'Cooling');
  const addBadge = (cls: string, text: string, title?: string) => {
    const el = document.createElement('span');
    el.className = 'ps-dd-model-badge ' + cls;
    el.textContent = text;
    if (title) el.title = title;
    choose.append(el);
  };
  if (model.free_tier) addBadge('ps-dd-model-badge--free', freeLabel);
  if (model.health && !model.health.admissible) {
    const isExhausted = model.health.status === 'exhausted';
    addBadge(
      isExhausted ? 'ps-dd-model-badge--exhausted' : 'ps-dd-model-badge--cooled',
      isExhausted ? exhaustedLabel : cooledLabel,
      formatProviderHealthTooltip(model.health, translated),
    );
  }
  if (model.unregistered || model.pending_identity) {
    if (model.metadata_provenance === 'upstream_reported') {
      addBadge('ps-dd-model-badge--upstream', upstreamLabel);
    } else {
      addBadge('ps-dd-model-badge--unreg', unregLabel);
    }
  }

  const opts = model.provider_options || [];
  const caps = model.capabilities || [];
  const hasThinking = Boolean(model.thinking_default || caps.includes('thinking'));
  const hasVision = caps.includes('vision');
  const hasAudio = caps.includes('audio_chat') || caps.includes('audio');
  const hasVideo = caps.includes('video');
  const hasFree = Boolean(model.free_tier || model.has_free_option || opts.some(o => o.free_tier));
  const hasDirect = Boolean(
    model.has_direct_option !== undefined
      ? model.has_direct_option
      : (opts.length > 0 ? opts.some(o => !o.is_local_cli) : (!model.is_local_cli && !model.external_runtime)),
  );
  const hasPaid = Boolean(
    model.service_tier === 'paid'
    || model.service_tier === 'subscription'
    || opts.some(o => o.service_tier === 'paid' || o.service_tier === 'subscription' || !o.free_tier),
  );

  if (model.availability === 'no_route') {
    const notice = document.createElement('span'); notice.className = 'ps-dd-provider-tag';
    // External runtimes report no_route when the resident engine predates
    // CLI-backed turns; say so plainly instead of the generic unavailable.
    notice.textContent = model.external_runtime
      ? badgeText('modelPicker.runtimeOutdated', ports.text('mobile.depthUnavailable'))
      : ports.text('mobile.depthUnavailable');
    choose.title = notice.textContent;
    choose.append(notice);
  } else if (coordinatorCliBlocked) {
    const notice = document.createElement('span'); notice.className = 'ps-dd-provider-tag';
    notice.textContent = badgeText('modelPicker.coordinatorNativeOnly', 'Standard chat only');
    choose.title = badgeText('modelPicker.coordinatorCliNotice', notice.textContent);
    choose.append(notice);
  } else {
    const ctxText = formatContextWindow(model.context_window);
    if (hasThinking || hasVision || ctxText) {
      const meta = document.createElement('span');
      meta.className = 'ps-dd-meta';
      if (hasThinking) {
        const tip = badgeText('modelCapability.thinking', 'Thinking');
        const cap = document.createElement('span');
        cap.className = 'ps-dd-cap-icon';
        cap.title = tip;
        cap.setAttribute('aria-hidden', 'true');
        cap.innerHTML = CAP_THINKING;
        meta.append(cap);
      }
      if (hasVision) {
        const tip = badgeText('modelCapability.vision', 'Vision');
        const cap = document.createElement('span');
        cap.className = 'ps-dd-cap-icon';
        cap.title = tip;
        cap.setAttribute('aria-hidden', 'true');
        cap.innerHTML = CAP_VISION;
        meta.append(cap);
      }
      if (ctxText) {
        const ctx = document.createElement('span');
        ctx.className = 'ps-dd-ctx';
        ctx.textContent = ctxText;
        ctx.title = `${model.context_window?.toLocaleString()} tokens`;
        meta.append(ctx);
      }
      choose.append(meta);
    }
  }

  row.append(choose);
  row.onclick = event => {
    event.stopPropagation();
    if (!disabled) select(model);
  };

  const haystack = [
    searchVariants(label),
    searchVariants(model.model_id),
    searchVariants(model.creator_id || ''),
    searchVariants(model.creator_name || ''),
    searchVariants(model.provider_id || ''),
    searchVariants(model.provider_name || ''),
    searchVariants(model.external_runtime?.subscription || ''),
    ...(model.wire_model_ids || []).map(searchVariants),
    ...caps,
    hasThinking ? 'thinking reasoning 推理 思考' : '',
    hasVision ? 'vision image multimodal 视觉 图片 多模态' : '',
    hasAudio ? 'audio voice 音频 语音' : '',
    hasVideo ? 'video 视频' : '',
    hasFree ? `free 免费 ${freeLabel}` : '',
    hasPaid ? 'paid 付费 subscription 订阅' : '',
    hasDirect ? 'api direct 直连' : '',
    (model.is_local_cli || model.external_runtime || opts.some(o => o.is_local_cli)) ? 'cli local 本机' : '',
    (model.unregistered || model.pending_identity)
      ? `unregistered 未注册 pending 待补全 upstream 上游元数据 ${upstreamLabel} ${unregLabel}`
      : '',
    ...opts.flatMap(option => [
      searchVariants(option.provider_name),
      searchVariants(option.provider_id),
      option.service_tier || '',
      option.channel_kind || '',
      ...(option.wire_model_ids || []).map(searchVariants),
    ]),
    options.extraSearch || '',
  ].join(' ').toLowerCase();
  row.dataset.search = haystack;

  const distinctProviders = [...new Map((model.provider_options || []).map(option => [option.provider_id, option])).values()];
  const rowCheck = document.createElement('span');
  rowCheck.className = 'ps-dd-row-check';
  rowCheck.setAttribute('aria-hidden', 'true');
  let lastActive: boolean | null = null;

  const view: ModelRowView = {
    model,
    element: row,
    choose,
    refresh(selection = ports.selection()) {
      const active = isCurrentModel(model, selection);
      row.classList.toggle('active', active);
      row.setAttribute('aria-selected', String(active));
      choose.setAttribute('aria-pressed', String(active));
      if (lastActive !== active) {
        lastActive = active;
        rowCheck.innerHTML = active ? PROVIDER_CHECK : '';
      }
      if (view.chipLabel) {
        const pinnedId = preferredProvider(model, selection);
        const matchedOpt = model.provider_options?.find(option => option.provider_id === pinnedId);
        let chipText: string;
        let chipTitle: string;
        if (matchedOpt) {
          chipText = matchedOpt.free_tier && !model.free_tier
            ? `${matchedOpt.provider_name} · ${freeLabel}`
            : matchedOpt.provider_name;
          const optHealthTip = formatProviderHealthTooltip(matchedOpt.health, translated);
          chipTitle = optHealthTip ? `${chipText} — ${optHealthTip}` : chipText;
          view.chip?.setAttribute('data-pinned', 'true');
          view.chip?.classList.toggle('ps-dd-provider-chip--exhausted', Boolean(matchedOpt.health && !matchedOpt.health.admissible));
        } else {
          const primary = distinctProviders[0];
          const healthyAuto = distinctProviders.find(o => !o.health || o.health.admissible);
          const effectivePrimary = healthyAuto || primary;
          const more = Math.max(0, distinctProviders.length - 1);
          const autoSummary = effectivePrimary && more > 0
            ? translated('modelPicker.autoProviderSummary', { provider: effectivePrimary.provider_name, more })
            : '';
          chipText = autoSummary || translated('modelPicker.autoProvider') || '自动服务商';
          const primaryDown = Boolean(primary?.health && !primary.health.admissible);
          const failoverTip = primaryDown && healthyAuto && healthyAuto !== primary
            ? (translated('modelPicker.autoFailoverHint', { provider: healthyAuto.provider_name })
              || `Primary exhausted · auto via ${healthyAuto.provider_name}`)
            : '';
          chipTitle = failoverTip
            ? `${failoverTip} (${formatProviderHealthTooltip(primary?.health, translated)})`
            : distinctProviders.length > 1
              ? `${chipText} (${distinctProviders.map(o => o.provider_name).join(' / ')})`
              : chipText;
          view.chip?.removeAttribute('data-pinned');
          view.chip?.classList.toggle('ps-dd-provider-chip--exhausted', Boolean(model.health && !model.health.admissible));
        }
        view.chipLabel.textContent = chipText;
        if (view.chip) view.chip.title = chipTitle;
        view.chipLabel.title = chipTitle;
      }
    },
  };

  /* One source surface for every route kind. In By-Creator mode, multi-Provider
   * Models show an informative Auto summary (`自动 · OpenCode Go +1`) on the
   * clickable preference chip; in By-Provider mode the group header names the
   * Provider so each row shows its Creator cleanly instead. */
  if (byProvider) {
    const creatorLabel = model.creator_name || model.creator_id || '';
    if (creatorLabel) {
      const chip = document.createElement('span');
      chip.className = 'ps-dd-provider-chip ps-dd-provider-chip--static ps-dd-provider-chip--creator';
      chip.title = creatorLabel;
      const chipLabel = document.createElement('span');
      chipLabel.className = 'ps-dd-provider-chip-label';
      chipLabel.textContent = creatorLabel;
      chip.append(chipLabel);
      row.append(chip);
    }
  } else if (model.routing_v2 && !model.pending_identity && distinctProviders.length > 1) {
    const chip = createButton({ label: '', variant: 'ghost', size: 'sm' }, document);
    chip.classList.add('ps-dd-provider-chip'); chip.setAttribute('aria-haspopup', 'listbox'); chip.setAttribute('aria-expanded', 'false');
    chip.setAttribute('aria-label', label + ' 服务商偏好'); chip.title = '服务商偏好；自动模式会在同一模型的可用服务商间轮转';
    const chipLabel = document.createElement('span'); chipLabel.className = 'ps-dd-provider-chip-label';
    const arrow = document.createElement('span'); arrow.className = 'ps-dd-provider-chip-arrow'; arrow.innerHTML = PROVIDER_ARROW; arrow.setAttribute('aria-hidden', 'true');
    chip.append(chipLabel, arrow);
    chip.onclick = event => { event.stopPropagation(); handlers.toggle(chip, model); };
    if (handlers.hover) {
      chip.addEventListener('pointerenter', event => {
        if (event.pointerType === 'mouse') handlers.hover!(chip, model);
      });
    }
    if (handlers.leave) {
      chip.addEventListener('pointerleave', event => {
        if (event.pointerType === 'mouse') handlers.leave!(chip, event);
      });
    }
    chip.onkeydown = event => {
      if (event.key === 'ArrowLeft') {
        event.preventDefault();
        event.stopPropagation();
        choose.focus();
      } else if (event.key !== 'Escape' && event.key !== 'ArrowDown' && event.key !== 'ArrowUp' && event.key !== 'Home' && event.key !== 'End') {
        event.stopPropagation();
      }
    };
    view.chip = chip;
    view.chipLabel = chipLabel;
    row.append(chip);
  } else {
    const source = model.external_runtime
      ? (model.provider_name || model.external_runtime.subscription)
      : model.pending_identity
        ? (model.provider_name || model.provider_id || '')
        : distinctProviders.length === 1
          ? distinctProviders[0].provider_name
          : (model.provider_name && model.provider_name !== '自动服务商' ? model.provider_name : '');
    if (source) {
      const chip = document.createElement('span');
      chip.className = 'ps-dd-provider-chip ps-dd-provider-chip--static'; chip.title = source;
      const chipLabel = document.createElement('span'); chipLabel.className = 'ps-dd-provider-chip-label'; chipLabel.textContent = source;
      chip.append(chipLabel); row.append(chip);
    }
  }

  row.append(rowCheck);
  view.refresh();
  views.push(view);
  const searchRow: SearchRow = {
    element: row,
    haystack,
    section,
    disabled,
    direct: hasDirect,
    free: hasFree,
    thinking: hasThinking,
    vision: hasVision,
  };
  filter.addRow(searchRow);
  return searchRow;
}
