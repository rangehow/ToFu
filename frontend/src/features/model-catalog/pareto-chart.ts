/**
 * Cost × Artificial Analysis Pareto chart for canonical Models.
 *
 * Read-only, exact AA matches. A score and task cost always come from the
 * same benchmark row. Only the separate price view uses model token rates.
 */

import {
  MODEL_BRAND_COLORS,
  MODEL_BRAND_ICONS,
} from '../../core/model-brand-icons';
import { t } from '../../i18n';
import { createDisclosureSummary, createTabs } from '../../ui';
import { blendedModelCost, countAaScoredModels, filterGroupsByKind } from './model';
import type { ModelCatalogRow, VendorGroup } from './types';

export interface ParetoPoint {
  modelId: string;
  label: string;
  vendorLabel: string;
  brand: string;
  rawCost: number;
  quality: number;
  /** Reasoning effort of one AA depth-variant point, when named. */
  effort?: string | null;
  onFrontier: boolean;
}

export interface ParetoExclusion {
  modelId: string;
  label: string;
  quality: number;
}

type CostMetric = 'task' | 'blended';

export interface ParetoOptions {
  metric?: CostMetric;
  toUsd?: (value: number, currency: string) => number;
  /** AA Intelligence Index version every plotted score belongs to. */
  indexVersion?: number | null;
}

/** `` v5`` suffix naming the AA index version; empty while it is unknown. */
export function aaIndexVersionSuffix(version: number | null | undefined): string {
  return typeof version === 'number' && Number.isFinite(version) && version > 0
    ? ` v${version}`
    : '';
}

const SVG_NS = 'http://www.w3.org/2000/svg';
const MARGIN = { top: 28, right: 44, bottom: 62, left: 68 };
export const MARKER_CLEARANCE_PX = 20;
const SPREAD_STEP_PX = 7;
const SPREAD_MAX_STEPS = 140;
const GOLDEN_ANGLE = 2.399963229728653;
const CLUSTER_FRAME_PAD_X = 13;
const CLUSTER_FRAME_HALF_HEIGHT = 14;
let activeOverlay: HTMLElement | null = null;
let activeEscapeHandler: ((event: KeyboardEvent) => void) | null = null;
let returnFocus: HTMLElement | null = null;

function svgElement<K extends keyof SVGElementTagNameMap>(
  tag: K,
  attributes: Record<string, string>,
  text?: string,
): SVGElementTagNameMap[K] {
  const node = document.createElementNS(SVG_NS, tag);
  for (const [name, value] of Object.entries(attributes)) node.setAttribute(name, value);
  if (text !== undefined) node.textContent = text;
  return node;
}

function metricLabel(metric: CostMetric): string {
  return metric === 'task' ? t('modelCatalog.aa.chartTask') : t('modelCatalog.aa.chartBlend');
}

function metricUnit(metric: CostMetric): string {
  return metric === 'task' ? 'USD / Task' : 'USD / 1M tokens';
}

function costLabel(cost: number, metric: CostMetric): string {
  return '$' + (metric === 'task' ? cost : Number(cost.toPrecision(6)));
}

/** Token prices are never a substitute for the benchmark's USD/task. */
function blendedUsd(model: ModelCatalogRow, toUsd: ParetoOptions['toUsd']): number | null {
  const aaPrice = blendedModelCost(model.aa?.pricing ?? null);
  if (aaPrice !== null) return aaPrice;
  const price = blendedModelCost(model.pricing);
  if (price === null) return null;
  const currency = (model.pricing?.currency || 'USD').toUpperCase();
  if (currency === 'USD') return price;
  const usd = toUsd?.(price, currency);
  return usd != null && Number.isFinite(usd) && usd > 0 ? usd : null;
}

interface PlotCandidate {
  model: ModelCatalogRow;
  vendorLabel: string;
  label: string;
  effort: string | null;
  quality: number;
  rawCost: number | null;
}

/**
 * Identity of the AA-tested model behind a registration: the matched AA row
 * slug when present, else the normalized leaf of the model id. Two rows in
 * the catalog can name the same benchmarked model (`kimi-k2.5` next to
 * `kimi/kimi-k2.5`); the key is what collapses them to one chart point.
 */
function plotIdentityKey(model: ModelCatalogRow, slug: string): string {
  if (slug) return `${model.creatorId}::${slug.toLowerCase()}`;
  const leaf = model.modelId.includes('/')
    ? model.modelId.slice(model.modelId.lastIndexOf('/') + 1)
    : model.modelId;
  return `${model.creatorId}::${leaf.toLowerCase().replace(/[^a-z0-9]/g, '')}`;
}

/**
 * Plottable beats unplottable (the point is never lost to a namespaced twin
 * without a price); then the bare canonical id beats a provider-namespaced
 * re-registration; shorter then lexicographic ids keep ties deterministic.
 */
function comparePlotCandidates(left: PlotCandidate, right: PlotCandidate): number {
  const rank = (candidate: PlotCandidate) => [
    candidate.rawCost === null ? 1 : 0,
    candidate.model.modelId.includes('/') ? 1 : 0,
    candidate.model.modelId.length,
  ];
  const leftRank = rank(left);
  const rightRank = rank(right);
  for (let index = 0; index < leftRank.length; index += 1) {
    if (leftRank[index] !== rightRank[index]) return leftRank[index] - rightRank[index];
  }
  return left.model.modelId.localeCompare(right.model.modelId);
}

/** Expand before deduplication: one registration can have several distinct
 * scored efforts, including some without a cost. Never borrow across efforts. */
function collectPlotCandidates(groups: VendorGroup[], options: ParetoOptions): PlotCandidate[] {
  const best = new Map<string, PlotCandidate>();
  for (const group of groups) {
    for (const model of group.models) {
      const aa = model.aa;
      if (!aa || model.kind !== 'chat') continue;
      const variants = aa.variants?.filter((v) => Number.isFinite(v.intelligence)) ?? [];
      const blended = options.metric === 'blended' ? blendedUsd(model, options.toUsd) : null;
      for (const row of variants.length ? variants : [aa]) {
        const quality = row.intelligence;
        if (quality == null || !Number.isFinite(quality)) continue;
        const cost = options.metric === 'blended' ? blended : row.cost_per_task;
        const effort = row.effort ?? null;
        const candidate = {
          model, vendorLabel: group.label, quality, effort,
          label: row.aa_name || model.displayName,
          rawCost: cost != null && Number.isFinite(cost) && cost >= 0 ? cost : null,
        };
        const key = `${plotIdentityKey(model, row.aa_slug || aa.aa_slug)}::${effort ?? ''}`;
        const previous = best.get(key);
        if (!previous || comparePlotCandidates(candidate, previous) < 0) best.set(key, candidate);
      }
    }
  }
  return [...best.values()];
}

/** The same partition drives the plotted points, coverage and exclusions. */
function projectPareto(groups: VendorGroup[], options: ParetoOptions) {
  const points: ParetoPoint[] = [];
  const excluded: ParetoExclusion[] = [];
  for (const { model, quality, label, vendorLabel, effort, rawCost } of collectPlotCandidates(groups, options)) {
    const modelId = `${model.creatorId}/${model.modelId}`;
    if (rawCost === null) {
      excluded.push({ modelId, label, quality });
    } else {
      points.push({ modelId, label, quality, rawCost, vendorLabel, effort, brand: model.brand, onFrontier: false });
    }
  }
  excluded.sort((a, b) => b.quality - a.quality || a.label.localeCompare(b.label));
  const ordered = [...points].sort((left, right) => (
    left.rawCost - right.rawCost || right.quality - left.quality
  ));
  let best: ParetoPoint | undefined;
  for (const point of ordered) {
    if (!best || point.quality > best.quality) best = point;
    // Two identical measurements are co-optimal, not arbitrary winners by input order.
    point.onFrontier = point.rawCost === best.rawCost && point.quality === best.quality;
  }
  return { points, excluded, frontier: ordered.filter((point) => point.onFrontier) };
}

export function buildParetoPoints(groups: VendorGroup[], options: ParetoOptions = {}): ParetoPoint[] {
  return projectPareto(groups, options).points;
}

export interface CostAxisDomain {
  logMin: number;
  logMax: number;
  hasPositive: boolean;
}

/**
 * Log10 x-axis domain from the positive raw costs. Free ($0) Models do not
 * stretch the log axis: they render in a dedicated lane at the left edge.
 */
export function costAxisDomain(points: readonly ParetoPoint[]): CostAxisDomain {
  const positive = points
    .map((point) => point.rawCost)
    .filter((cost) => cost > 0);
  if (!positive.length) return { logMin: -2, logMax: 1, hasPositive: false };
  return {
    logMin: Math.log10(Math.min(...positive)) - 0.04,
    logMax: Math.log10(Math.max(...positive)) + 0.04,
    hasPositive: true,
  };
}

export function buildParetoExclusions(groups: VendorGroup[], options: ParetoOptions = {}): ParetoExclusion[] {
  return projectPareto(groups, options).excluded;
}

export interface SpreadBounds {
  minX: number;
  minY: number;
  maxX: number;
  maxY: number;
}

function clampValue(value: number, low: number, high: number): number {
  return Math.min(high, Math.max(low, value));
}

export interface SpreadCluster {
  /** Placed row y (identical to the shared data y — clusters never move vertically). */
  y: number;
  /** Placed marker-center extents of the horizontal row. */
  left: number;
  right: number;
  count: number;
}

export interface SpreadResult<T> {
  items: T[];
  clusters: SpreadCluster[];
}

/**
 * Deterministically fan out markers that would overlap. Markers sharing one
 * exact data coordinate (same price, same score) spread HORIZONTALLY around
 * their anchor — the y (AA score) never moves — and are reported as one
 * cluster so the chart can draw a dashed group frame. Lone markers keep their
 * exact position; near-miss collisions still spiral around the anchor and
 * stay inside the plot bounds.
 */
export function spreadMarkers<T extends { x: number; y: number }>(
  items: readonly T[],
  bounds: SpreadBounds,
): SpreadResult<T> {
  const ordered = items
    .map((item, index) => ({ item, index }))
    .sort((left, right) => (
      left.item.x - right.item.x || left.item.y - right.item.y || left.index - right.index
    ));
  const placed: { x: number; y: number }[] = [];
  const spread = new Array<T>(items.length);
  const clusters: SpreadCluster[] = [];
  const collidesAt = (x: number, y: number) => placed.some(
    (other) => Math.hypot(other.x - x, other.y - y) < MARKER_CLEARANCE_PX,
  );
  const spiralPlace = (entry: { item: T; index: number }) => {
    const { item, index } = entry;
    let x = clampValue(item.x, bounds.minX, bounds.maxX);
    let y = clampValue(item.y, bounds.minY, bounds.maxY);
    if (collidesAt(x, y)) {
      for (let step = 1; step <= SPREAD_MAX_STEPS; step += 1) {
        const radius = SPREAD_STEP_PX * Math.sqrt(step);
        const angle = step * GOLDEN_ANGLE;
        x = clampValue(item.x + radius * Math.cos(angle), bounds.minX, bounds.maxX);
        y = clampValue(item.y + radius * Math.sin(angle), bounds.minY, bounds.maxY);
        if (!collidesAt(x, y)) break;
      }
    }
    placed.push({ x, y });
    spread[index] = { ...item, x, y };
  };

  let cursor = 0;
  while (cursor < ordered.length) {
    const anchor = ordered[cursor];
    let end = cursor + 1;
    while (end < ordered.length
        && ordered[end].item.x === anchor.item.x
        && ordered[end].item.y === anchor.item.y) {
      end += 1;
    }
    const run = ordered.slice(cursor, end);
    cursor = end;
    if (run.length === 1) {
      spiralPlace(anchor);
      continue;
    }
    // Same-coordinate cluster: one horizontal row at the shared y.
    const count = run.length;
    const halfSpan = ((count - 1) / 2) * MARKER_CLEARANCE_PX;
    const anchorX = clampValue(anchor.item.x, bounds.minX, bounds.maxX);
    const anchorY = clampValue(anchor.item.y, bounds.minY, bounds.maxY);
    const baseShift = halfSpan * 2 <= bounds.maxX - bounds.minX
      ? clampValue(anchorX, bounds.minX + halfSpan, bounds.maxX - halfSpan) - anchorX
      : null;
    const rowClear = (shift: number) => run.every((_, i) => {
      const x = anchorX + shift + (i - (count - 1) / 2) * MARKER_CLEARANCE_PX;
      return x >= bounds.minX - 1e-6 && x <= bounds.maxX + 1e-6 && !collidesAt(x, anchorY);
    });
    let shift: number | null = null;
    if (baseShift !== null) {
      if (rowClear(baseShift)) {
        shift = baseShift;
      } else {
        for (let step = 1; step <= SPREAD_MAX_STEPS; step += 1) {
          const delta = step * MARKER_CLEARANCE_PX;
          if (rowClear(baseShift + delta)) { shift = baseShift + delta; break; }
          if (rowClear(baseShift - delta)) { shift = baseShift - delta; break; }
        }
      }
    }
    if (shift === null) {
      // Pathological crowding (row wider than the lane or fully boxed in):
      // each member falls back to the spiral.
      for (const entry of run) spiralPlace(entry);
      continue;
    }
    const xs = run.map((_, i) => anchorX + shift + (i - (count - 1) / 2) * MARKER_CLEARANCE_PX);
    run.forEach((entry, i) => {
      placed.push({ x: xs[i], y: anchorY });
      spread[entry.index] = { ...entry.item, x: xs[i], y: anchorY };
    });
    clusters.push({
      y: anchorY,
      left: xs[0],
      right: xs[xs.length - 1],
      count,
    });
  }
  return { items: spread, clusters };
}

interface LabelBox {
  x0: number;
  y0: number;
  x1: number;
  y1: number;
}

function labelWidth(label: string): number {
  let units = 0;
  for (const char of label) units += char.charCodeAt(0) > 0xff ? 2 : 1;
  return units * 5.2;
}

function boxesOverlap(left: LabelBox, right: LabelBox): boolean {
  return left.x0 < right.x1 && right.x0 < left.x1 && left.y0 < right.y1 && right.y0 < left.y1;
}

const LABEL_FONT_SPEC = '800 9px ui-monospace, SFMono-Regular, Menlo, monospace';
const CHIP_PAD_X = 6;
const CHIP_HEIGHT = 15;
const CHIP_ROW_PITCH = 17;
const CHIP_MIN_GAP_X = 10;
const CHIP_LIFT_PX = 6;
const FRONTIER_GLYPH_RADIUS = 8.5;
let measureContext: CanvasRenderingContext2D | null | undefined;

/** Real rendered width when a canvas is available; the estimate is the fallback. */
function measureLabelWidth(label: string): number {
  if (measureContext === undefined) {
    measureContext = document.createElement('canvas').getContext('2d');
    if (measureContext) measureContext.font = LABEL_FONT_SPEC;
  }
  return measureContext ? measureContext.measureText(label).width : labelWidth(label);
}

export interface FrontierLabelAnchor {
  x: number;
  y: number;
  width: number;
}

export interface FrontierLabelSegment {
  x1: number;
  y1: number;
  x2: number;
  y2: number;
}

export interface FrontierLabelMarker {
  x: number;
  y: number;
  r: number;
}

export interface FrontierLabelPlacement {
  cx: number;
  chip: LabelBox;
  row: number;
  leader: boolean;
}

function segmentIntersectsBox(segment: FrontierLabelSegment, box: LabelBox): boolean {
  const left = Math.max(Math.min(segment.x1, segment.x2), box.x0);
  const right = Math.min(Math.max(segment.x1, segment.x2), box.x1);
  if (left > right) return false;
  if (segment.x1 === segment.x2) {
    return Math.min(segment.y1, segment.y2) <= box.y1
      && Math.max(segment.y1, segment.y2) >= box.y0;
  }
  const yAt = (x: number) => segment.y1
    + ((segment.y2 - segment.y1) * (x - segment.x1)) / (segment.x2 - segment.x1);
  return Math.min(yAt(left), yAt(right)) <= box.y1
    && Math.max(yAt(left), yAt(right)) >= box.y0;
}

function circleOverlapsBox(marker: FrontierLabelMarker, box: LabelBox): boolean {
  const nearX = clampValue(marker.x, box.x0, box.x1);
  const nearY = clampValue(marker.y, box.y0, box.y1);
  return Math.hypot(marker.x - nearX, marker.y - nearY) < marker.r;
}

/**
 * Prefer the closest free row over a marker, considering lateral space even
 * near the top edge. Never overwrite a chip when no slot fits: all frontier
 * rows remain available by focus, pointer and in the exact-value table.
 */
export function layoutFrontierLabels(
  anchors: readonly FrontierLabelAnchor[],
  obstacles: {
    segments: readonly FrontierLabelSegment[];
    markers: readonly FrontierLabelMarker[];
    minX: number;
    maxX: number;
    minY: number;
  },
): (FrontierLabelPlacement | null)[] {
  const ordered = anchors
    .map((anchor, index) => ({ anchor, index }))
    .sort((left, right) => left.anchor.x - right.anchor.x || left.index - right.index);
  const placed: LabelBox[] = [];
  const placements = new Array<FrontierLabelPlacement | null>(anchors.length).fill(null);
  const collides = (chip: LabelBox): boolean => {
    const padded: LabelBox = {
      x0: chip.x0 - CHIP_MIN_GAP_X, y0: chip.y0,
      x1: chip.x1 + CHIP_MIN_GAP_X, y1: chip.y1,
    };
    return placed.some((other) => boxesOverlap(other, padded))
      || obstacles.segments.some((segment) => segmentIntersectsBox(segment, chip))
      || obstacles.markers.some((marker) => circleOverlapsBox(marker, chip));
  };
  for (const { anchor, index } of ordered) {
    const chipWidth = anchor.width + CHIP_PAD_X * 2;
    const clampCx = (value: number) => clampValue(
      value,
      obstacles.minX + chipWidth / 2,
      obstacles.maxX - chipWidth / 2,
    );
    const chipAt = (cx: number, y1: number): LabelBox => ({
      x0: cx - chipWidth / 2, y0: y1 - CHIP_HEIGHT,
      x1: cx + chipWidth / 2, y1,
    });
    const rowY1 = (row: number) => anchor.y
      - FRONTIER_GLYPH_RADIUS - CHIP_LIFT_PX - row * CHIP_ROW_PITCH;
    if (chipWidth > obstacles.maxX - obstacles.minX) continue;
    const maxRow = Math.floor((rowY1(0) - CHIP_HEIGHT - obstacles.minY) / CHIP_ROW_PITCH);
    const maxShift = Math.ceil((obstacles.maxX - obstacles.minX) / CHIP_ROW_PITCH);
    let chosen: { cx: number; chip: LabelBox; row: number } | null = null;
    // Search by displacement from the anchor, preferring vertical movement on ties.
    for (let distance = 0; distance <= maxRow + maxShift && !chosen; distance += 1) {
      for (let row = Math.min(maxRow, distance); row >= Math.max(0, distance - maxShift); row -= 1) {
        const shift = (distance - row) * CHIP_ROW_PITCH;
        for (const dx of shift ? [-shift, shift] : [0]) {
          const cx = clampCx(anchor.x + dx);
          const chip = chipAt(cx, rowY1(row));
          if (!collides(chip)) {
            chosen = { cx, chip, row };
            break;
          }
        }
        if (chosen) break;
      }
    }
    if (!chosen) continue;
    placed.push(chosen.chip);
    placements[index] = {
      cx: chosen.cx,
      chip: chosen.chip,
      row: chosen.row,
      leader: chosen.row > 0 || Math.abs(chosen.cx - anchor.x) > 2,
    };
  }
  return placements;
}

function appendBrandGlyph(marker: SVGGElement, brand: string, size: number): void {
  const source = MODEL_BRAND_ICONS[brand] ?? MODEL_BRAND_ICONS.generic;
  const holder = document.createElementNS(SVG_NS, 'g');
  holder.innerHTML = source;
  const glyph = holder.firstElementChild as SVGSVGElement | null;
  if (!glyph) return;
  glyph.setAttribute('x', String(-size / 2));
  glyph.setAttribute('y', String(-size / 2));
  glyph.setAttribute('width', String(size));
  glyph.setAttribute('height', String(size));
  const color = MODEL_BRAND_COLORS[brand] ?? MODEL_BRAND_COLORS.generic;
  glyph.setAttribute('color', color);
  if (!glyph.hasAttribute('fill')) glyph.setAttribute('fill', color);
  // CSS transforms apply reliably to a <g> wrapper; an inner <svg> ignores
  // them in some engines, which silently killed the hover zoom.
  const zoom = document.createElementNS(SVG_NS, 'g');
  zoom.classList.add('stg-mc-pareto-glyph');
  zoom.appendChild(glyph);
  marker.appendChild(zoom);
}

function renderChart(points: ParetoPoint[], metric: CostMetric, readout: HTMLElement): SVGSVGElement {
  const width = 1240;
  const height = 660;
  const plotWidth = width - MARGIN.left - MARGIN.right;
  const plotHeight = height - MARGIN.top - MARGIN.bottom;
  const hasFree = points.some((point) => point.rawCost <= 0);
  const laneWidth = hasFree ? 64 : 0;
  const laneRight = MARGIN.left + laneWidth;
  const laneX = MARGIN.left + laneWidth / 2;
  const logWidth = MARGIN.left + plotWidth - laneRight;
  const domain = costAxisDomain(points);
  const qualities = points.map((point) => point.quality);
  let yMin = Math.max(0, Math.floor((Math.min(...qualities) - 2) / 5) * 5);
  let yMax = Math.ceil((Math.max(...qualities) + 2) / 5) * 5;
  if (yMin >= yMax) yMax = yMin + 10;
  const xLog = (cost: number) => laneRight
    + ((Math.log10(cost) - domain.logMin) / (domain.logMax - domain.logMin)) * logWidth;
  const y = (quality: number) => MARGIN.top
    + (1 - (quality - yMin) / (yMax - yMin)) * plotHeight;

  const svg = svgElement('svg', {
    class: 'stg-mc-pareto-chart',
    viewBox: `0 0 ${width} ${height}`,
    role: 'group',
    'aria-label': metricLabel(metric) + ' × AA Index',
  });
  svg.appendChild(svgElement('rect', {
    x: String(MARGIN.left), y: String(MARGIN.top),
    width: String(plotWidth), height: String(plotHeight),
    rx: '4', class: 'stg-mc-pareto-plot',
  }));

  if (hasFree) {
    svg.appendChild(svgElement('rect', {
      x: String(MARGIN.left), y: String(MARGIN.top),
      width: String(laneWidth), height: String(plotHeight),
      class: 'stg-mc-pareto-lane',
    }));
    svg.appendChild(svgElement('line', {
      x1: String(laneRight), y1: String(MARGIN.top),
      x2: String(laneRight), y2: String(MARGIN.top + plotHeight),
      class: 'stg-mc-pareto-lane-divider',
    }));
    svg.appendChild(svgElement('text', {
      x: String(laneX), y: String(MARGIN.top + plotHeight + 22),
      class: 'stg-mc-pareto-tick', 'text-anchor': 'middle',
    }, '$0'));
  }
  if (domain.hasPositive) {
    const ticks: number[] = [];
    for (let decade = Math.ceil(domain.logMin); decade <= Math.floor(domain.logMax); decade += 1) {
      ticks.push(Number((10 ** decade).toPrecision(1)));
    }
    // Narrow ranges need at least one meaningful scale mark, even for a single price.
    if (!ticks.length) {
      const paid = points.map((point) => point.rawCost).filter((value) => value > 0);
      const low = Math.min(...paid);
      const high = Math.max(...paid);
      ticks.push(low);
      if (xLog(high) - xLog(low) > measureLabelWidth(costLabel(low, metric)) + CHIP_MIN_GAP_X) ticks.push(high);
    }
    for (const tick of ticks) {
      const tickX = xLog(tick);
      svg.appendChild(svgElement('line', {
        x1: String(tickX), y1: String(MARGIN.top),
        x2: String(tickX), y2: String(MARGIN.top + plotHeight),
        class: 'stg-mc-pareto-grid',
      }));
      svg.appendChild(svgElement('text', {
        x: String(tickX), y: String(MARGIN.top + plotHeight + 22),
        class: 'stg-mc-pareto-tick', 'text-anchor': 'middle',
      }, costLabel(tick, metric)));
    }
  }
  const yStep = yMax - yMin <= 25 ? 5 : 10;
  for (let tick = yMin; tick <= yMax; tick += yStep) {
    const tickY = y(tick);
    svg.appendChild(svgElement('line', {
      x1: String(MARGIN.left), y1: String(tickY),
      x2: String(MARGIN.left + plotWidth), y2: String(tickY),
      class: 'stg-mc-pareto-grid',
    }));
    svg.appendChild(svgElement('text', {
      x: String(MARGIN.left - 12), y: String(tickY + 4),
      class: 'stg-mc-pareto-tick', 'text-anchor': 'end',
    }, String(tick)));
  }
  svg.appendChild(svgElement('text', {
    x: String(MARGIN.left + plotWidth / 2), y: String(height - 14),
    class: 'stg-mc-pareto-axis-label', 'text-anchor': 'middle',
  }, `${metricLabel(metric)} · ${metricUnit(metric)}${domain.hasPositive ? ' (log)' : ''}`));
  svg.appendChild(svgElement('text', {
    class: 'stg-mc-pareto-axis-label', 'text-anchor': 'middle',
    transform: `translate(20 ${MARGIN.top + plotHeight / 2}) rotate(-90)`,
  }, 'AA Intelligence Index'));

  const anchors = points.map((point) => ({
    point,
    x: point.rawCost > 0 ? xLog(point.rawCost) : laneX,
    y: y(point.quality),
  }));
  const freeLane = spreadMarkers(anchors.filter(({ point }) => point.rawCost <= 0), {
    minX: MARGIN.left + 11,
    minY: MARGIN.top + 11,
    maxX: laneRight - 11,
    maxY: MARGIN.top + plotHeight - 11,
  });
  const paidLane = spreadMarkers(anchors.filter(({ point }) => point.rawCost > 0), {
    minX: laneRight + 11,
    minY: MARGIN.top + 11,
    maxX: MARGIN.left + plotWidth - 9,
    maxY: MARGIN.top + plotHeight - 9,
  });
  const positioned = [...freeLane.items, ...paidLane.items];
  for (const cluster of [...freeLane.clusters, ...paidLane.clusters]) {
    svg.appendChild(svgElement('rect', {
      x: (cluster.left - CLUSTER_FRAME_PAD_X).toFixed(1),
      y: (cluster.y - CLUSTER_FRAME_HALF_HEIGHT).toFixed(1),
      width: (cluster.right - cluster.left + CLUSTER_FRAME_PAD_X * 2).toFixed(1),
      height: String(CLUSTER_FRAME_HALF_HEIGHT * 2),
      rx: '8',
      class: 'stg-mc-pareto-cluster-frame',
    }));
  }
  // Connect only comparable efforts, not an adjacent provider or a different model.
  const ladders = new Map<string, typeof positioned>();
  for (const item of positioned) {
    const key = item.point.modelId;
    const ladder = ladders.get(key) ?? [];
    ladder.push(item);
    ladders.set(key, ladder);
  }
  const drawLine = (items: typeof positioned, className: string) => {
    if (items.length < 2) return;
    items.sort((a, b) => a.point.rawCost - b.point.rawCost || a.point.quality - b.point.quality);
    const path = svgElement('path', {
      d: items.map(({ x, y }, i) => (i ? 'L' : 'M') + x.toFixed(1) + ' ' + y.toFixed(1)).join(' '),
      class: className, fill: 'none',
    });
    svg.appendChild(path);
    return path;
  };
  const depthPaths = new Map<string, SVGPathElement>();
  for (const [key, ladder] of ladders) {
    const path = drawLine(ladder, 'stg-mc-pareto-depth');
    if (path) depthPaths.set(key, path);
  }
  const frontier = positioned.filter(({ point }) => point.onFrontier);
  drawLine(frontier, 'stg-mc-pareto-frontier');
  let highlighted: SVGPathElement | undefined;

  const ordered = [...positioned].sort(
    (left, right) => Number(left.point.onFrontier) - Number(right.point.onFrontier),
  );
  for (const { point, x: pointX, y: pointY } of ordered) {
    const size = point.onFrontier ? 17 : 13;
    const hitRadius = size / 2 + 9;
    const marker = svgElement('g', {
      transform: `translate(${pointX.toFixed(1)} ${pointY.toFixed(1)})`,
      class: `stg-mc-pareto-point${point.onFrontier ? ' is-frontier' : ''}`,
      tabindex: '0',
    });
    const amount = costLabel(point.rawCost, metric);
    const suffix = metric === 'task' ? '/Task' : '/1M tokens';
    const summary = `${point.label} · AA ${point.quality} · ${amount}${suffix}`;
    marker.setAttribute('role', 'img');
    marker.setAttribute('aria-label', summary);
    marker.appendChild(svgElement('title', {}, summary + '\n' + point.vendorLabel + ' · ' + point.modelId));
    const inspect = () => {
      readout.textContent = summary;
      highlighted?.classList.remove('is-active');
      highlighted = depthPaths.get(point.modelId);
      highlighted?.classList.add('is-active');
    };
    marker.addEventListener('pointerenter', inspect);
    marker.addEventListener('focus', inspect);
    marker.addEventListener('click', inspect);
    appendBrandGlyph(marker, point.brand, size);
    marker.appendChild(svgElement('circle', {
      r: String(hitRadius), class: 'stg-mc-pareto-hit',
    }));
    if (!point.onFrontier) {
      marker.appendChild(svgElement('text', {
        y: String(-(size / 2 + 8)), 'text-anchor': 'middle',
        class: 'stg-mc-pareto-hover-label',
      }, point.label));
    }
    svg.appendChild(marker);
  }
  if (frontier.length) {
    const anchors = frontier.map(({ x: pointX, y: pointY, point }) => ({
      x: pointX, y: pointY, width: measureLabelWidth(point.label),
    }));
    const segments = frontier.slice(1).map((entry, index) => ({
      x1: frontier[index].x, y1: frontier[index].y,
      x2: entry.x, y2: entry.y,
    }));
    const markers = positioned.map(({ point, x: pointX, y: pointY }) => ({
      x: pointX, y: pointY, r: (point.onFrontier ? 17 : 13) / 2 + 2,
    }));
    const placements = layoutFrontierLabels(anchors, {
      segments,
      markers,
      minX: MARGIN.left + 4,
      maxX: MARGIN.left + plotWidth - 4,
      minY: 4,
    });
    frontier.forEach(({ point, x: pointX, y: pointY }, index) => {
      const placement = placements[index];
      if (!placement) return;
      const callout = svgElement('g', { class: 'stg-mc-pareto-callout' });
      if (placement.leader) {
        callout.appendChild(svgElement('line', {
          x1: placement.cx.toFixed(1), y1: placement.chip.y1.toFixed(1),
          x2: pointX.toFixed(1), y2: (pointY - 10).toFixed(1),
          class: 'stg-mc-pareto-callout-leader',
        }));
      }
      callout.appendChild(svgElement('rect', {
        x: placement.chip.x0.toFixed(1), y: placement.chip.y0.toFixed(1),
        width: (placement.chip.x1 - placement.chip.x0).toFixed(1),
        height: (placement.chip.y1 - placement.chip.y0).toFixed(1),
        rx: '4', class: 'stg-mc-pareto-callout-chip',
      }));
      callout.appendChild(svgElement('text', {
        x: placement.cx.toFixed(1),
        y: ((placement.chip.y0 + placement.chip.y1) / 2).toFixed(1),
        'text-anchor': 'middle', 'dominant-baseline': 'central',
        class: 'stg-mc-pareto-point-label',
      }, point.label));
      svg.appendChild(callout);
    });
  }
  return svg;
}

function frontierDetails(frontier: ParetoPoint[], metric: CostMetric): HTMLDetailsElement {
  const details = document.createElement('details');
  details.className = 'stg-mc-pareto-values';
  const label = t('modelCatalog.aa.chartFrontier', { n: frontier.length });
  const table = document.createElement('table');
  table.setAttribute('aria-label', label);
  const head = table.createTHead().insertRow();
  for (const title of [t('settings.matrixModelColSolo'), 'AA Index', metricUnit(metric)]) {
    const th = document.createElement('th');
    th.scope = 'col';
    th.textContent = title;
    head.appendChild(th);
  }
  const body = table.createTBody();
  for (const point of frontier) {
    const tr = body.insertRow();
    tr.insertCell().textContent = point.label;
    tr.insertCell().textContent = String(point.quality);
    tr.insertCell().textContent = costLabel(point.rawCost, metric);
  }
  details.append(createDisclosureSummary(document, label), table);
  return details;
}

export function closeParetoDialog(): void {
  activeOverlay?.remove();
  activeOverlay = null;
  if (activeEscapeHandler) document.removeEventListener('keydown', activeEscapeHandler);
  activeEscapeHandler = null;
  if (returnFocus?.isConnected) returnFocus.focus();
  returnFocus = null;
}

export function openParetoDialog(
  groups: VendorGroup[],
  options: ParetoOptions = {},
): HTMLElement | null {
  const chat = filterGroupsByKind(groups, 'chat');
  const scored = countAaScoredModels(chat);
  if (!scored) return null;
  const unscored = chat.reduce((n, group) => n + group.models.length, 0) - scored;
  closeParetoDialog();
  returnFocus = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  const overlay = document.createElement('div');
  overlay.className = 'stg-mc-pareto-overlay';
  const dialog = document.createElement('section');
  dialog.className = 'stg-mc-pareto-dialog';
  dialog.setAttribute('role', 'dialog');
  dialog.setAttribute('aria-modal', 'true');
  const title = t('modelCatalog.aa.chartTitle') + aaIndexVersionSuffix(options.indexVersion);
  dialog.setAttribute('aria-label', title);

  const head = document.createElement('header');
  head.className = 'stg-mc-pareto-head';
  const heading = document.createElement('div');
  const name = document.createElement('strong');
  name.textContent = title;
  const coverage = document.createElement('span');
  heading.append(name, coverage);
  head.appendChild(heading);
  const closeButton = document.createElement('button');
  closeButton.type = 'button';
  closeButton.className = 'stg-mc-pareto-close';
  closeButton.setAttribute('aria-label', t('common.close'));
  closeButton.innerHTML = '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M6 6l12 12M18 6L6 18"/></svg>';
  closeButton.addEventListener('click', closeParetoDialog);
  head.appendChild(closeButton);

  const body = document.createElement('div');
  body.className = 'stg-mc-pareto-body';
  // createTabs activates the first panel immediately. Build the other diagram
  // only on demand and keep keyboard focus on the tab across view changes.
  const views = (['task', 'blended'] as const).map((metric) => ({
    id: metric, label: metricLabel(metric), panel: document.createElement('div'),
  }));
  const tabs = createTabs({
    tabs: views,
    activeId: options.metric ?? 'task',
    onChange(id) {
      const view = views.find((item) => item.id === id)!;
      const { id: metric, panel } = view;
      if (!panel.hasChildNodes()) {
        const { points, excluded, frontier } = projectPareto(chat, { ...options, metric });
        panel.dataset.coverage = t('modelCatalog.aa.chartCoverage', { n: points.length });
        if (points.length) {
          const readout = document.createElement('div');
          readout.className = 'stg-mc-pareto-readout';
          readout.textContent = t('modelCatalog.aa.chartLegend');
          const plot = document.createElement('div');
          plot.className = 'stg-mc-pareto-scroll';
          plot.appendChild(renderChart(points, metric, readout));
          const guide = document.createElement('div');
          guide.className = 'stg-mc-pareto-guide';
          guide.append(frontierDetails(frontier, metric), readout);
          panel.append(guide, plot);
        }
        const note = document.createElement('p');
        note.className = 'stg-mc-pareto-note';
        note.textContent = metric === 'task'
          ? t('modelCatalog.aa.chartTaskNote') : t('modelCatalog.aa.chartBlendNote');
        if (unscored > 0) {
          note.textContent += ' ' + t('modelCatalog.aa.chartUnscored', {
            n: unscored, s: unscored === 1 ? '' : 's',
          });
        }
        panel.appendChild(note);
        if (excluded.length) {
          const details = document.createElement('details');
          details.className = 'stg-mc-pareto-missing';
          details.open = !points.length;
          const label = metric === 'task'
            ? t('modelCatalog.aa.chartMissingTask', { n: excluded.length })
            : t('modelCatalog.aa.chartMissingPrice', { n: excluded.length });
          const names = document.createElement('p');
          names.textContent = excluded.map((entry) => entry.label + ' (AA ' + entry.quality + ')').join(' · ');
          details.append(createDisclosureSummary(document, label), names);
          panel.appendChild(details);
        }
      }
      coverage.textContent = panel.dataset.coverage + ' · ' + metricUnit(metric);
    },
  });
  const arena = document.createElement('a');
  arena.className = 'stg-mc-pareto-arena';
  arena.href = 'https://arena.ai/leaderboard/agent';
  arena.target = '_blank';
  arena.rel = 'noopener noreferrer';
  arena.textContent = t('modelCatalog.aa.chartArena') + ' ↗';
  body.append(tabs.el, arena);
  dialog.append(head, body);
  overlay.appendChild(dialog);
  overlay.addEventListener('click', (event) => {
    if (event.target === overlay) closeParetoDialog();
  });
  activeEscapeHandler = (event) => {
    if (event.key === 'Escape') closeParetoDialog();
  };
  document.addEventListener('keydown', activeEscapeHandler);
  document.body.appendChild(overlay);
  activeOverlay = overlay;
  closeButton.focus();
  return overlay;
}
