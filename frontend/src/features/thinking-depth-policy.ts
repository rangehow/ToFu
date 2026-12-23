/** Pure reasoning-depth projection and label policy.
 * Kept separate from the interactive DOM slider widget (`thinking-depth-slider.ts`)
 * so startup pays zero bytes for pointer/keyboard slider DOM code.
 */
import type { ReasoningControls } from '../api/api-v1-model-routing.generated';

export const THINKING_DEPTH_LEVELS = ['off', 'low', 'medium', 'high', 'xhigh', 'max'] as const;
export type ThinkingDepth = string;
export const THINKING_DEPTH_LABELS: Record<string, string> = {
  default: 'Default',
  off: 'Off',
  enabled: 'On',
  lowest: 'Lowest',
  minimal: 'Min',
  low: 'Low',
  medium: 'Med',
  high: 'High',
  xhigh: 'xHigh',
  max: 'Max',
  ultra: 'Ultra',
  persistent: 'Persistent',
};
export type ReasoningControl = ReasoningControls;
export interface DepthOptions {
  levels: readonly ThinkingDepth[];
  visible?: boolean;
  persistent?: boolean;
  defaultDepth?: string | null;
  available?: boolean;
  notice?: string;
  restoration?: ReasoningControls['restoration'];
}

/** Server facts only: confirmed identity uses exact Creator + Model + Provider;
 * pending identity uses exact Provider + Offering. Undefined means old backend. */
export function projectReasoningControl(
  rows: readonly ReasoningControl[] | undefined,
  ref: { creator_id?: string; model_id?: string; provider_id?: string; offering_id?: string } | null | undefined,
  providerId: string = '',
  displayedModelId: string = '',
): DepthOptions | undefined {
  if (rows === undefined) return undefined;
  const matches = rows.filter(row => ref?.offering_id
    ? row.provider_id === ref.provider_id && row.offering_id === ref.offering_id
    : !!ref?.creator_id && !!ref.model_id && row.creator_id === ref.creator_id
      && row.model_id === ref.model_id && row.provider_id === providerId && !row.offering_id);
  let row = matches.length === 1 ? matches[0] : undefined;
  if (!row && !ref?.offering_id && !ref?.model_id && displayedModelId) {
    const byModel = rows.filter(candidate => candidate.model_id === displayedModelId
      && candidate.creator_id && candidate.provider_id === providerId && !candidate.offering_id);
    row = byModel.length === 1 ? byModel[0] : undefined;
  }
  if (!row && !ref?.offering_id && providerId && !!ref?.creator_id && !!ref.model_id) {
    const automatic = rows.filter(candidate => candidate.creator_id === ref.creator_id
      && candidate.model_id === ref.model_id && !candidate.provider_id && !candidate.offering_id);
    row = automatic.length === 1 ? automatic[0] : undefined;
  }
  const levels = row?.support === 'supported'
    ? row.depths.filter(depth => depth !== 'off' || row.can_disable === true) : [];
  const notice = row?.availability === 'no_route' ? 'mobile.depthNoRoute'
    : !row || row.support === 'unknown' ? 'mobile.depthUnconfigured'
    : row.support === 'supported' && levels.every(d => d === 'default') ? 'mobile.depthNoCommon'
    : levels.filter(d => d !== 'default').length === 1 ? 'mobile.depthFixed' : '';
  return {
    levels: [...new Set<ThinkingDepth>(['default', ...levels])],
    visible: row?.support !== 'unsupported' && !!(ref?.model_id || ref?.offering_id || row),
    persistent: row?.support === 'supported' && row.availability !== 'no_route' && row.persistent === true,
    restoration: row?.restoration,
    defaultDepth: row?.default_depth,
    available: row?.support === 'supported' && row.availability !== 'no_route',
    notice,
  };
}

export function displayThinkingDepth(depth: string | null | undefined): ThinkingDepth {
  if (depth === 'ultra') return 'ultra';
  return (THINKING_DEPTH_LEVELS as readonly string[]).includes(depth as string) ? depth as ThinkingDepth : 'medium';
}

export function restoredDepth(
  depth: string,
  selectable: readonly string[],
  restoration: DepthOptions['restoration'] | undefined,
): string {
  if (depth === 'default' || selectable.includes(depth)) return depth;
  const replacement = restoration?.replacements?.[depth] ?? restoration?.fallback;
  return replacement && selectable.includes(replacement) ? replacement : depth;
}

export function selectableLevels(levels: readonly string[]): readonly string[] {
  const native = levels.filter(depth => depth !== 'default');
  return native.length ? native : ['default'];
}

export function paintedRung(
  depth: string,
  selectable: readonly string[],
  defaultDepth: string | null | undefined,
  restoration: DepthOptions['restoration'] | undefined,
): string {
  if (depth === 'default') return defaultDepth && selectable.includes(defaultDepth) ? defaultDepth : 'default';
  if (selectable.includes(depth)) return depth;
  const mapped = restoredDepth(depth, selectable, restoration);
  if (mapped === depth && restoration?.fallback === 'default' && defaultDepth && selectable.includes(defaultDepth)) {
    return defaultDepth;
  }
  return mapped;
}

/** The depth a turn submits for a saved depth: exactly the rung the slider
 * paints for it on this route (`capable` is what `sync` receives), so the wire
 * never carries the follow-the-model token while a concrete rung is shown.
 * Unknown capabilities and unmapped tokens pass through verbatim. */
export function effectiveThinkingDepth(
  depth: string | null | undefined,
  capable: boolean | DepthOptions,
): string | null | undefined {
  // Persistent needs a positive route declaration, including on older servers.
  if (depth === 'persistent') {
    if (typeof capable !== 'boolean' && capable.persistent) return depth;
    depth = 'default';
  }
  if (typeof capable === 'boolean') return capable ? displayThinkingDepth(depth) : depth;
  return paintedRung(depth || 'default', selectableLevels([...new Set(capable.levels)]),
    capable.defaultDepth, capable.restoration);
}
