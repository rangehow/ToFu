/** Display grouping, ordering, recents and fold planning. Map keys accept arbitrary canonical IDs; no DOM or persistence. */
import type { ModelDisplayUnit } from '../../core/model-display-fold';
import {
  isCurrentModel,
  type ChannelKind,
  type ModelPickerPorts,
  type PickerGroupMode,
  type PickerModel,
} from './types';
export interface PickerGroup {
  key: string;
  name: string;
  providerId?: string;
  isLocalCli?: boolean;
  channelKind?: ChannelKind;
  models: PickerModel[];
  units: ModelDisplayUnit<PickerModel>[];
}

function isChatModelKind(model: PickerModel): boolean {
  return !model.model_kind || model.model_kind === 'chat';
}

export function planModelPicker(
  models: readonly PickerModel[],
  ports: ModelPickerPorts,
  mode: PickerGroupMode = 'by_creator',
) {
  const selection = ports.selection(), hidden = ports.hiddenModels();
  const visible = models.filter(model =>
    isCurrentModel(model, selection)
    || (
      !hidden.has(model.model_id)
      && isChatModelKind(model)
      && ports.isChatModel(model)
      && (model.availability !== 'no_route' || Boolean(model.external_runtime))
    ),
  );
  const groups = new Map<string, PickerGroup>(), firstById = new Map<string, PickerModel>();
  for (const model of visible) {
    if (!firstById.has(model.model_id)) firstById.set(model.model_id, model);
  }

  if (mode === 'by_provider') {
    for (const model of visible) {
      const opts = model.routing_v2 && !model.pending_identity && model.provider_options?.length
        ? model.provider_options : null;
      if (opts) {
        const seenProviders = new Set<string>();
        for (const opt of opts) {
          if (seenProviders.has(opt.provider_id)) continue;
          seenProviders.add(opt.provider_id);
          const matchingOpts = opts.filter(o => o.provider_id === opt.provider_id);
          const allFree = matchingOpts.every(o => Boolean(o.free_tier));
          const anyFree = matchingOpts.some(o => Boolean(o.free_tier));
          const wires = [...new Set(matchingOpts.flatMap(o => o.wire_model_ids || []))];
          const key = JSON.stringify(['provider', opt.provider_id]);
          let group = groups.get(key);
          if (!group) {
            group = {
              key,
              name: opt.provider_name || opt.provider_id,
              providerId: opt.provider_id,
              isLocalCli: Boolean(opt.is_local_cli),
              channelKind: opt.channel_kind,
              models: [],
              units: [],
            };
            groups.set(key, group);
          }
          group.models.push({
            ...model,
            pinned_provider_id: opt.provider_id,
            provider_id: opt.provider_id,
            provider_name: opt.provider_name,
            offering_id: opt.offering_id || '',
            free_tier: allFree,
            has_free_option: anyFree,
            has_direct_option: !opt.is_local_cli,
            service_tier: allFree ? 'free' : opt.service_tier,
            channel_kind: opt.channel_kind,
            is_local_cli: Boolean(opt.is_local_cli),
            availability: opt.availability ?? model.availability,
            context_window: opt.context_window ?? model.context_window,
            max_output_tokens: opt.max_output_tokens ?? model.max_output_tokens,
            pricing: opt.pricing ?? model.pricing,
            reasoning_efforts: opt.reasoning_efforts ?? model.reasoning_efforts,
            wire_model_ids: wires.length ? wires : model.wire_model_ids,
          });
        }
      } else {
        const pid = model.provider_id || (model.external_runtime ? `local_cli:${model.external_runtime.subscription}` : 'default');
        const pname = (model.provider_name && model.provider_name !== '自动服务商')
          ? model.provider_name
          : (ports.groupLabel(ports.groupKey(model), model) || pid);
        const key = JSON.stringify(['provider', pid]);
        let group = groups.get(key);
        if (!group) {
          group = {
            key,
            name: pname,
            providerId: pid,
            isLocalCli: Boolean(model.is_local_cli || model.external_runtime),
            channelKind: model.channel_kind,
            models: [],
            units: [],
          };
          groups.set(key, group);
        }
        group.models.push(model);
      }
    }
    const ordered = [...groups.values()];
    ordered.sort((a, b) => {
      const cliDiff = (a.isLocalCli ? 1 : 0) - (b.isLocalCli ? 1 : 0);
      if (cliDiff !== 0) return cliDiff;
      if (ports.compare) return ports.compare(a.name || a.key, b.name || b.key);
      return (a.name || a.key).localeCompare(b.name || b.key, undefined, { numeric: true, sensitivity: 'base' });
    });
    for (const group of ordered) {
      if (ports.compare) group.models.sort(ports.compare);
      group.units = group.models.map(model => ({ kind: 'single', face: model, members: [model] }));
    }
    const recents = ports.fold && visible.length > 8
      ? ports.recentIds().filter(id => firstById.has(id)).map(id => firstById.get(id)!) : [];
    return { visible, groups: ordered, recents };
  }

  for (const model of visible) {
    const policyKey = ports.groupKey(model);
    const key = JSON.stringify([
      model.external_runtime
        ? 'external_runtime'
        : (model.routing_v2 ? (model.pending_identity ? 'pending' : 'creator') : 'legacy'),
      policyKey,
    ]);
    let group = groups.get(key);
    if (!group) { group = { key, name: ports.groupLabel(policyKey, model), models: [], units: [] }; groups.set(key, group); }
    group.models.push(model);
  }
  const ordered = [...groups.values()];
  if (ports.compare) ordered.sort((a, b) => ports.compare!(a.name || a.key, b.name || b.key));
  for (const group of ordered) {
    if (ports.compare) group.models.sort(ports.compare);
    group.units = ports.fold && !group.models.some(model => model.routing_v2 || model.external_runtime)
      ? ports.fold(group.models) : group.models.map(model => ({ kind: 'single', face: model, members: [model] }));
  }
  const recents = ports.fold && visible.length > 8
    ? ports.recentIds().filter(id => firstById.has(id)).map(id => firstById.get(id)!) : [];
  return { visible, groups: ordered, recents };
}
