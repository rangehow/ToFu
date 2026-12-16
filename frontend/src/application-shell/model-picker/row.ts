/** Model row presentation. Native menu/button factories own controls; routing selection and current preference are explicit ports. */
import { createButton } from '../../ui';
import {
  isCurrentModel,
  isExternalCliOnlyModel,
  preferredProvider,
  type ModelPickerPorts,
  type PickerGroupMode,
  type PickerModel,
  type PickerSelection,
} from './types';
import { PROVIDER_ARROW } from './glyphs';
import type { ModelPickerFilter, SearchRow } from './filter';
export interface ModelRowView { model: PickerModel; element: HTMLElement; chipLabel?: HTMLElement; refresh(selection?: PickerSelection): void }
export function renderModelRow(
  model: PickerModel,
  section: string,
  options: { sub?: boolean; rawId?: boolean; extraSearch?: string; groupMode?: PickerGroupMode },
  ports: ModelPickerPorts,
  filter: ModelPickerFilter,
  views: ModelRowView[],
  select: (model: PickerModel) => void,
  provider: (chip: HTMLElement, model: PickerModel) => void,
): SearchRow {
  const document = ports.document, row = document.createElement('div');
  const byProvider = options.groupMode === 'by_provider';
  row.className = 'preset-dropdown-item' + (options.sub ? ' ps-dd-sub-item' : '');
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
  const choose = createButton({ label: '', variant: 'ghost', size: 'sm', disabled }, document);
  choose.classList.add('ps-dd-model-choice'); choose.removeAttribute('role'); choose.tabIndex = 0;
  const icon = document.createElement('span'); icon.className = 'ps-dd-icon'; icon.innerHTML = ports.icon(ports.brand(model), 14) || '✦';
  const name = document.createElement('span'); name.className = 'ps-dd-label'; name.textContent = label; name.title = model.model_id;
  choose.append(icon, name);
  const translated = (key: string, params?: Record<string, unknown>) => {
    const value = ports.text(key, params);
    return value && value !== key ? value : '';
  };
  const badgeText = (key: string, fallback: string) => translated(key) || fallback;
  const freeLabel = badgeText('modelPicker.freeBadge', 'Free');
  const upstreamLabel = badgeText('modelPicker.upstreamBadge', 'Upstream');
  const unregLabel = badgeText('modelPicker.unregisteredBadge', 'Unregistered');
  const addBadge = (cls: string, text: string) => {
    const el = document.createElement('span');
    el.className = 'ps-dd-model-badge ' + cls;
    el.textContent = text;
    choose.append(el);
  };
  if (model.free_tier) addBadge('ps-dd-model-badge--free', freeLabel);
  if (model.unregistered || model.pending_identity) {
    if (model.metadata_provenance === 'upstream_reported') {
      addBadge('ps-dd-model-badge--upstream', upstreamLabel);
    } else {
      addBadge('ps-dd-model-badge--unreg', unregLabel);
    }
  }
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
  }
  row.append(choose);
  if (!disabled) row.onclick = () => select(model);
  const opts = model.provider_options || [];
  const caps = model.capabilities || [];
  const hasThinking = Boolean(model.thinking_default || caps.includes('thinking'));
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
  const haystack = [
    label,
    model.model_id,
    model.creator_id || '',
    model.creator_name || '',
    model.provider_id || '',
    model.provider_name || '',
    model.external_runtime?.subscription || '',
    ...(model.wire_model_ids || []),
    ...caps,
    hasThinking ? 'thinking reasoning 推理 思考' : '',
    hasFree ? `free 免费 ${freeLabel}` : '',
    hasPaid ? 'paid 付费 subscription 订阅' : '',
    hasDirect ? 'api direct 直连' : '',
    (model.is_local_cli || model.external_runtime || opts.some(o => o.is_local_cli)) ? 'cli local 本机' : '',
    (model.unregistered || model.pending_identity)
      ? `unregistered 未注册 pending 待补全 upstream 上游元数据 ${upstreamLabel} ${unregLabel}`
      : '',
    ...opts.flatMap(option => [
      option.provider_name,
      option.provider_id,
      option.service_tier || '',
      option.channel_kind || '',
      ...(option.wire_model_ids || []),
    ]),
    options.extraSearch || '',
  ].join(' ').toLowerCase();
  row.dataset.search = haystack;
  const distinctProviders = [...new Map((model.provider_options || []).map(option => [option.provider_id, option])).values()];
  const view: ModelRowView = { model, element: row, refresh(selection = ports.selection()) {
    const active = isCurrentModel(model, selection);
    row.classList.toggle('active', active); choose.setAttribute('aria-pressed', String(active));
    if (view.chipLabel) {
      const matchedOpt = model.provider_options?.find(option => option.provider_id === preferredProvider(model, selection));
      let chipText: string;
      let chipTitle: string;
      if (matchedOpt) {
        chipText = matchedOpt.free_tier && !model.free_tier
          ? `${matchedOpt.provider_name} · ${freeLabel}`
          : matchedOpt.provider_name;
        chipTitle = chipText;
      } else {
        const primary = distinctProviders[0];
        const more = Math.max(0, distinctProviders.length - 1);
        const autoSummary = primary && more > 0
          ? translated('modelPicker.autoProviderSummary', { provider: primary.provider_name, more })
          : '';
        chipText = autoSummary || translated('modelPicker.autoProvider') || '自动服务商';
        chipTitle = distinctProviders.length > 1
          ? `${chipText} (${distinctProviders.map(o => o.provider_name).join(' / ')})`
          : chipText;
      }
      view.chipLabel.textContent = chipText; view.chipLabel.title = chipTitle;
    }
  } };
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
    chip.append(chipLabel, arrow); chip.onclick = event => { event.stopPropagation(); provider(chip, model); };
    chip.onkeydown = event => { if (event.key !== 'Escape') event.stopPropagation(); };
    view.chipLabel = chipLabel; row.append(chip);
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
  view.refresh(); views.push(view);
  const searchRow: SearchRow = {
    element: row,
    haystack,
    section,
    disabled,
    direct: hasDirect,
    free: hasFree,
    thinking: hasThinking,
  };
  filter.addRow(searchRow);
  return searchRow;
}
