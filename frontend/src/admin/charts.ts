/** Pure DOM/SVG interactive chart primitives for the Commercial Command Center.
 * Zero external charting libraries, zero innerHTML interpolation, crisp retina SVG.
 */

import type { TrendBucket } from './analytics';

const SVG_NS = 'http://www.w3.org/2000/svg';

function svgEl<K extends keyof SVGElementTagNameMap>(
  doc: Document,
  tag: K,
  attrs: Record<string, string | number> = {},
): SVGElementTagNameMap[K] {
  const node = doc.createElementNS(SVG_NS, tag);
  for (const [k, v] of Object.entries(attrs)) {
    node.setAttribute(k, String(v));
  }
  return node;
}

export function createSparklineSvg(
  doc: Document,
  values: readonly number[],
  strokeColor: string,
): SVGSVGElement {
  const w = 96;
  const h = 30;
  const padY = 4;
  const svg = svgEl(doc, 'svg', {
    class: 'sc-sparkline',
    viewBox: `0 0 ${w} ${h}`,
    width: w,
    height: h,
    'aria-hidden': 'true',
  });

  const pts = values.length > 1 ? values : [0, values[0] ?? 0];
  const max = Math.max(...pts, 1);
  const min = Math.min(...pts, 0);
  const span = Math.max(max - min, 1);

  const coords = pts.map((v, i) => {
    const x = (i / (pts.length - 1)) * w;
    const y = h - padY - ((v - min) / span) * (h - padY * 2);
    return [x, y] as const;
  });

  const linePoints = coords.map(([x, y]) => `${x.toFixed(1)},${y.toFixed(1)}`).join(' ');
  const areaPoints = `0,${h} ${linePoints} ${w},${h}`;

  const gradId = `sc-sp-${Math.random().toString(36).slice(2, 8)}`;
  const defs = svgEl(doc, 'defs');
  const grad = svgEl(doc, 'linearGradient', { id: gradId, x1: '0', y1: '0', x2: '0', y2: '1' });
  grad.append(
    svgEl(doc, 'stop', { offset: '0%', 'stop-color': strokeColor, 'stop-opacity': '0.28' }),
    svgEl(doc, 'stop', { offset: '100%', 'stop-color': strokeColor, 'stop-opacity': '0.0' }),
  );
  defs.append(grad);
  svg.append(defs);

  svg.append(svgEl(doc, 'polygon', { points: areaPoints, fill: `url(#${gradId})` }));
  svg.append(svgEl(doc, 'polyline', {
    points: linePoints,
    fill: 'none',
    stroke: strokeColor,
    'stroke-width': '1.8',
    'stroke-linecap': 'round',
    'stroke-linejoin': 'round',
  }));

  const last = coords[coords.length - 1];
  svg.append(svgEl(doc, 'circle', {
    cx: last[0].toFixed(1),
    cy: last[1].toFixed(1),
    r: '2.4',
    fill: strokeColor,
  }));

  return svg;
}

export function createTrendChart(
  doc: Document,
  buckets: readonly TrendBucket[],
  formatValue: (bucket: TrendBucket) => string,
  accentColor: string,
): HTMLElement {
  const wrap = doc.createElement('div');
  wrap.className = 'sc-trend-wrap';

  const readout = doc.createElement('div');
  readout.className = 'sc-trend-readout';
  const totalCount = buckets.reduce((sum, b) => sum + b.count, 0);
  const peak = buckets.reduce((best, b) => (b.value > best.value ? b : best), buckets[0] ?? {
    label: '', fullLabel: '', value: 0, count: 0, minor: 0n,
  });
  const defaultReadout = totalCount > 0
    ? `区间累计 ${totalCount} 笔 · 峰值 ${peak.fullLabel}（${formatValue(peak)}）`
    : '当前时间窗口暂无记录 · 签发首笔订单后自动绘制增长曲线';
  readout.textContent = defaultReadout;
  wrap.append(readout);

  const w = 540;
  const h = 176;
  const padTop = 14;
  const padBottom = 26;
  const padLeft = 10;
  const padRight = 10;
  const plotW = w - padLeft - padRight;
  const plotH = h - padTop - padBottom;

  const svg = svgEl(doc, 'svg', {
    class: 'sc-trend-svg',
    viewBox: `0 0 ${w} ${h}`,
    role: 'img',
    'aria-label': '收款与发码趋势图',
  });

  // Subtle horizontal guide lines
  for (let i = 0; i <= 3; i += 1) {
    const y = padTop + (plotH * i) / 3;
    svg.append(svgEl(doc, 'line', {
      x1: padLeft,
      x2: w - padRight,
      y1: y.toFixed(1),
      y2: y.toFixed(1),
      stroke: 'rgba(255,255,255,0.06)',
      'stroke-dasharray': i === 3 ? '' : '3 4',
    }));
  }

  const maxVal = Math.max(...buckets.map(b => b.value), 1);
  const n = Math.max(buckets.length, 1);
  const stepX = plotW / n;
  const barW = Math.max(10, Math.min(28, stepX * 0.56));

  const gradId = `sc-bar-${Math.random().toString(36).slice(2, 8)}`;
  const defs = svgEl(doc, 'defs');
  const grad = svgEl(doc, 'linearGradient', { id: gradId, x1: '0', y1: '0', x2: '0', y2: '1' });
  grad.append(
    svgEl(doc, 'stop', { offset: '0%', 'stop-color': accentColor, 'stop-opacity': '0.92' }),
    svgEl(doc, 'stop', { offset: '100%', 'stop-color': accentColor, 'stop-opacity': '0.24' }),
  );
  defs.append(grad);
  svg.append(defs);

  const lineCoords: string[] = [];

  buckets.forEach((b, idx) => {
    const cx = padLeft + stepX * idx + stepX / 2;
    const ratio = b.value > 0 ? Math.max(0.06, b.value / maxVal) : 0;
    const barH = ratio * plotH;
    const y = padTop + plotH - barH;
    lineCoords.push(`${cx.toFixed(1)},${(b.value > 0 ? y : padTop + plotH).toFixed(1)}`);

    const group = svgEl(doc, 'g', { class: 'sc-trend-col' });
    // Invisible hover target for easy pointer interaction
    group.append(svgEl(doc, 'rect', {
      x: (padLeft + stepX * idx).toFixed(1),
      y: padTop,
      width: stepX.toFixed(1),
      height: plotH,
      fill: 'transparent',
    }));

    if (barH > 0) {
      group.append(svgEl(doc, 'rect', {
        class: 'sc-trend-bar',
        x: (cx - barW / 2).toFixed(1),
        y: y.toFixed(1),
        width: barW.toFixed(1),
        height: barH.toFixed(1),
        rx: '4',
        fill: `url(#${gradId})`,
      }));
    } else {
      group.append(svgEl(doc, 'rect', {
        x: (cx - barW / 2).toFixed(1),
        y: (padTop + plotH - 2).toFixed(1),
        width: barW.toFixed(1),
        height: '2',
        rx: '1',
        fill: 'rgba(255,255,255,0.08)',
      }));
    }

    if (n <= 10 || idx % 2 === 0 || idx === n - 1) {
      const label = svgEl(doc, 'text', {
        x: cx.toFixed(1),
        y: h - 7,
        'text-anchor': 'middle',
        fill: '#7e889b',
        'font-size': '10.5',
      });
      label.textContent = b.label;
      group.append(label);
    }

    group.addEventListener('mouseenter', () => {
      readout.textContent = `${b.fullLabel} · ${formatValue(b)}（${b.count} 笔）`;
    });
    group.addEventListener('mouseleave', () => {
      readout.textContent = defaultReadout;
    });
    svg.append(group);
  });

  if (totalCount > 0 && lineCoords.length > 1) {
    svg.append(svgEl(doc, 'polyline', {
      points: lineCoords.join(' '),
      fill: 'none',
      stroke: accentColor,
      'stroke-width': '1.6',
      'stroke-opacity': '0.55',
      'stroke-linecap': 'round',
      'stroke-linejoin': 'round',
      'pointer-events': 'none',
    }));
  }

  wrap.append(svg);
  return wrap;
}

export interface DonutSlice {
  label: string;
  value: number;
  color: string;
  sublabel: string;
}

export function createDonutChart(
  doc: Document,
  slices: readonly DonutSlice[],
  centerTitle: string,
  centerSub: string,
): HTMLElement {
  const wrap = doc.createElement('div');
  wrap.className = 'sc-donut-wrap';

  const size = 148;
  const cx = size / 2;
  const cy = size / 2;
  const r = 54;
  const circumference = 2 * Math.PI * r;
  const total = slices.reduce((sum, s) => sum + Math.max(0, s.value), 0);

  const svg = svgEl(doc, 'svg', {
    class: 'sc-donut-svg',
    viewBox: `0 0 ${size} ${size}`,
    width: size,
    height: size,
    role: 'img',
    'aria-label': `${centerTitle} ${centerSub}`,
  });

  // Base track
  svg.append(svgEl(doc, 'circle', {
    cx,
    cy,
    r,
    fill: 'none',
    stroke: 'rgba(255,255,255,0.07)',
    'stroke-width': '15',
  }));

  if (total > 0) {
    let offset = 0;
    for (const s of slices) {
      if (s.value <= 0) continue;
      const frac = s.value / total;
      const segLen = Math.max(2, frac * circumference - (slices.filter(x => x.value > 0).length > 1 ? 2.5 : 0));
      svg.append(svgEl(doc, 'circle', {
        cx,
        cy,
        r,
        fill: 'none',
        stroke: s.color,
        'stroke-width': '15',
        'stroke-linecap': 'butt',
        'stroke-dasharray': `${segLen.toFixed(2)} ${(circumference - segLen).toFixed(2)}`,
        'stroke-dashoffset': (-offset).toFixed(2),
        transform: `rotate(-90 ${cx} ${cy})`,
      }));
      offset += frac * circumference;
    }
  }

  const titleText = svgEl(doc, 'text', {
    x: cx,
    y: cy - 2,
    'text-anchor': 'middle',
    fill: '#f4efe6',
    'font-size': '20',
    'font-weight': '700',
  });
  titleText.textContent = centerTitle;

  const subText = svgEl(doc, 'text', {
    x: cx,
    y: cy + 16,
    'text-anchor': 'middle',
    fill: '#8c96a8',
    'font-size': '10.5',
  });
  subText.textContent = centerSub;

  svg.append(titleText, subText);

  const legend = doc.createElement('div');
  legend.className = 'sc-donut-legend';
  for (const s of slices) {
    const row = doc.createElement('div');
    row.className = 'sc-donut-row';
    const left = doc.createElement('div');
    left.className = 'sc-donut-label';
    const dot = doc.createElement('span');
    dot.className = 'sc-dot';
    dot.style.background = s.color;
    const name = doc.createElement('span');
    name.textContent = s.label;
    left.append(dot, name);

    const right = doc.createElement('div');
    right.className = 'sc-donut-val';
    const pct = total > 0 ? Math.round((s.value / total) * 100) : 0;
    const strong = doc.createElement('strong');
    strong.textContent = s.sublabel;
    const muted = doc.createElement('span');
    muted.textContent = total > 0 ? `${pct}%` : '—';
    right.append(strong, muted);

    row.append(left, right);
    legend.append(row);
  }

  wrap.append(svg, legend);
  return wrap;
}
