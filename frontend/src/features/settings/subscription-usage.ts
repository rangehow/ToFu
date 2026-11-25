/** Settings → 订阅登录 local usage record. One read per opening paints an
 * overview summary on each tile and a per-login stats block (public-price
 * token equivalent plus a recent-day chart) on the detail cards. It reads
 * only the local-record projection, never credentials or provider billing.
 * Entry: subscriptionUsage.refresh(), called by the retained OAuth panel load.
 */
import {t} from '../../i18n';
import {request} from '../../api/transport';
import {createOAuthUsageClient, type OAuthLoginUsage, type OAuthUsageSummary} from '../../api/oauth-usage.generated';
import {currentSettingsReadSession} from './panel-read-session';

/** Display window of the detail chart; the server projection carries all days. */
const CHART_DAYS = 14;
const SVG_NS = 'http://www.w3.org/2000/svg';

let summary: OAuthUsageSummary | null = null;
let generation = 0;
let teardown: (() => void) | undefined;

function usd(value: number): string {
  if (!Number.isFinite(value) || value <= 0) return '$0';
  if (value < 0.01) return '$' + value.toFixed(4);
  if (value >= 10_000) return '$' + new Intl.NumberFormat(undefined, {notation: 'compact', maximumFractionDigits: 1}).format(value);
  return '$' + value.toFixed(2);
}

function tokens(value: number): string {
  return new Intl.NumberFormat(undefined, {notation: 'compact', maximumFractionDigits: 1}).format(Math.max(0, value));
}

function count(value: number): string {
  return new Intl.NumberFormat().format(Math.max(0, Math.trunc(value)));
}

function moment(ms: number | null | undefined): string {
  return typeof ms === 'number' && Number.isFinite(ms) ? new Date(ms).toLocaleString() : '';
}

function loginForCard(card: HTMLElement): OAuthLoginUsage | null {
  if (!summary) return null;
  if (card.id === 'oauthClaudeCard') return summary.providers?.claude ?? null;
  if (card.id === 'oauthCodexCard') return summary.providers?.codex ?? null;
  if (card.id === 'oauthKimiCard') return summary.providers?.kimi ?? null;
  const planKey = card.dataset.planKey;
  return planKey ? summary.plans?.[planKey] ?? null : null;
}

function loginForTile(tile: HTMLElement): OAuthLoginUsage | null {
  if (!summary) return null;
  const controls = tile.getAttribute('aria-controls') ?? '';
  if (controls === 'oauthDetailClaude') return summary.providers?.claude ?? null;
  if (controls === 'oauthDetailCodex') return summary.providers?.codex ?? null;
  if (controls === 'oauthDetailKimi') return summary.providers?.kimi ?? null;
  if (controls.startsWith('oauthPlanDetail-')) {
    return summary.plans?.[controls.slice('oauthPlanDetail-'.length)] ?? null;
  }
  return null;
}

function paintTiles(): void {
  for (const container of [document.getElementById('oauthSignInTiles'), document.getElementById('oauthPlanTiles')]) {
    if (!container) continue;
    for (const tile of container.querySelectorAll<HTMLElement>('.oauth-subscription-tile')) {
      const login = loginForTile(tile);
      const desired = login && login.requests > 0
        ? t('settings.subscriptionUsageTile', {cost: usd(login.costUsd), tokens: tokens(login.tokens)})
        : null;
      const existing = tile.querySelector<HTMLElement>('.oauth-subscription-usage');
      if (desired === null) {
        existing?.remove();
        continue;
      }
      // Idempotent: the container observer re-paints on every childList change.
      if (existing) {
        if (existing.textContent !== desired) existing.textContent = desired;
        continue;
      }
      const line = document.createElement('span');
      line.className = 'oauth-subscription-usage';
      line.textContent = desired;
      tile.append(line);
    }
  }
}

function svgEl(name: string, attrs: Record<string, string>): SVGElement {
  const el = document.createElementNS(SVG_NS, name);
  for (const [key, value] of Object.entries(attrs)) el.setAttribute(key, value);
  return el;
}

function chart(login: OAuthLoginUsage): HTMLElement {
  const today = new Date();
  const days: Array<{key: string; cost: number; tokens: number}> = [];
  for (let back = CHART_DAYS - 1; back >= 0; back--) {
    const date = new Date(Date.UTC(today.getUTCFullYear(), today.getUTCMonth(), today.getUTCDate() - back));
    const key = date.toISOString().slice(0, 10);
    const row = login.days[key];
    days.push({key, cost: row?.costUsd ?? 0, tokens: row?.tokens ?? 0});
  }
  const max = Math.max(0, ...days.map(day => day.cost));
  // The plot stretches to its container (preserveAspectRatio="none"); axis
  // copy is HTML so labels keep their font size instead of scaling with the
  // bar geometry.
  const svg = svgEl('svg', {viewBox: '0 0 280 44', class: 'oauth-usage-chart', role: 'img',
    preserveAspectRatio: 'none', 'aria-label': t('settings.subscriptionUsageChart', {n: CHART_DAYS})});
  for (const y of [14, 27]) {
    svg.append(svgEl('line', {x1: '0', y1: String(y), x2: '280', y2: String(y),
      class: 'oauth-usage-chart-grid', 'vector-effect': 'non-scaling-stroke'}));
  }
  svg.append(svgEl('line', {x1: '0', y1: '40', x2: '280', y2: '40',
    class: 'oauth-usage-chart-base', 'vector-effect': 'non-scaling-stroke'}));
  days.forEach((day, index) => {
    const positive = day.cost > 0;
    const height = positive ? Math.max(3, (day.cost / max) * 34) : 2;
    const bar = svgEl('rect', {
      x: String(index * 20 + 3), y: String(40 - height), width: '14', height: String(height),
      rx: '1.5', class: positive ? 'oauth-usage-chart-bar' : 'oauth-usage-chart-zero',
    });
    const title = svgEl('title', {});
    title.textContent = t('settings.subscriptionUsageDay', {date: day.key, cost: usd(day.cost), tokens: tokens(day.tokens)});
    bar.append(title);
    svg.append(bar);
  });
  const figure = document.createElement('div');
  figure.className = 'oauth-usage-figure';
  const axis = document.createElement('div');
  axis.className = 'oauth-usage-axis';
  for (const key of [days[0].key, days[CHART_DAYS - 1].key]) {
    const label = document.createElement('span');
    label.textContent = key.slice(5);
    axis.append(label);
  }
  figure.append(svg, axis);
  return figure;
}

function stat(value: string, label: string, unit = ''): HTMLElement {
  const cell = document.createElement('div');
  cell.className = 'oauth-usage-stat';
  const strong = document.createElement('span');
  strong.className = 'oauth-usage-value';
  // The unit keeps the exact display text; it is only a smaller typographic
  // part so the digits carry the hierarchy.
  if (unit && (value.startsWith(unit) || value.endsWith(unit))) {
    const badge = document.createElement('span');
    badge.className = 'oauth-usage-unit';
    badge.textContent = unit;
    if (value.startsWith(unit)) strong.append(badge, value.slice(unit.length));
    else strong.append(value.slice(0, -unit.length), badge);
  } else {
    strong.textContent = value;
  }
  const caption = document.createElement('span');
  caption.className = 'oauth-usage-label';
  caption.textContent = label;
  cell.append(strong, caption);
  return cell;
}

function paintCard(card: HTMLElement): void {
  let section = card.querySelector<HTMLElement>(':scope > .oauth-usage');
  const login = loginForCard(card);
  if (!login || login.requests <= 0) {
    section?.remove();
    return;
  }
  if (section?.dataset.generation === String(generation)) return;
  if (!section) {
    section = document.createElement('section');
    section.className = 'oauth-usage';
    card.append(section);
  }
  section.dataset.generation = String(generation);
  section.setAttribute('aria-label', t('settings.subscriptionUsageHeading'));
  const heading = document.createElement('h4');
  heading.className = 'oauth-usage-heading';
  heading.textContent = t('settings.subscriptionUsageHeading');
  const head = document.createElement('div');
  head.className = 'oauth-usage-head';
  head.append(heading);
  const stats = document.createElement('div');
  stats.className = 'oauth-usage-stats';
  const cost = login.pricedRequests > 0 ? usd(login.costUsd) : '—';
  const tokenText = tokens(login.tokens);
  stats.append(
    stat(cost, t('settings.subscriptionUsageEquivalent'), cost.startsWith('$') ? '$' : ''),
    stat(tokenText, t('settings.subscriptionUsageTokens'), /[A-Z]$/.test(tokenText) ? tokenText.slice(-1) : ''),
    stat(count(login.requests), t('settings.subscriptionUsageRequests')),
  );
  const notes = document.createElement('div');
  notes.className = 'oauth-usage-notes';
  const note = document.createElement('p');
  note.className = 'oauth-usage-note';
  note.textContent = t('settings.subscriptionUsageNote');
  notes.append(note);
  section.replaceChildren(head, stats, chart(login), notes);
  const window = summary?.window;
  if (window) {
    const line = document.createElement('p');
    line.className = 'oauth-usage-note';
    line.textContent = t('settings.oauthAccountsUsageWindow', {from: moment(window.fromMs), to: moment(window.toMs)});
    notes.append(line);
  }
  const lastUsed = moment(login.lastUsedAtMs);
  if (lastUsed) {
    const line = document.createElement('p');
    line.className = 'oauth-usage-note';
    line.textContent = t('settings.oauthAccountLastUsed', {time: lastUsed});
    notes.append(line);
  }
}

function paintDetails(): void {
  for (const id of ['oauthClaudeCard', 'oauthCodexCard', 'oauthKimiCard']) {
    const card = document.getElementById(id);
    if (card) paintCard(card);
  }
  for (const card of document.querySelectorAll<HTMLElement>('#oauthPlanKeyCards > [data-plan-key]')) {
    paintCard(card);
  }
}

function paint(): void {
  paintTiles();
  paintDetails();
}

function mount(): void {
  const session = currentSettingsReadSession();
  if (!session?.isCurrent()) return;
  teardown?.();
  const observers: MutationObserver[] = [];
  const watch = (id: string) => {
    const node = document.getElementById(id);
    if (!node) return;
    const observer = new MutationObserver(() => paint());
    observer.observe(node, {childList: true});
    observers.push(observer);
  };
  // Tiles and plan cards are rebuilt by their own presenters; re-paint the
  // retained summary whenever their lists change, and re-append a detail
  // block a provider presenter may have displaced.
  for (const id of ['oauthSignInTiles', 'oauthPlanTiles', 'oauthPlanKeyCards',
                    'oauthClaudeCard', 'oauthCodexCard', 'oauthKimiCard']) watch(id);
  const close = () => {
    for (const observer of observers) observer.disconnect();
    document.querySelectorAll('.oauth-subscription-usage').forEach(node => node.remove());
    document.querySelectorAll('.oauth-usage').forEach(node => node.remove());
    document.querySelectorAll('.oauth-plan-quota').forEach(node => node.remove());
    teardown = undefined;
  };
  session.scope.signal.addEventListener('abort', close, {once: true});
  teardown = close;
  paint();
}

async function refresh(): Promise<void> {
  const session = currentSettingsReadSession();
  if (!session?.isCurrent()) return;
  const client = createOAuthUsageClient({get: path => request(path, {signal: session.scope.signal})});
  let data: OAuthUsageSummary | null = null;
  try {
    data = await client.usage();
  } catch {
    return; // A failed read leaves the cards without a usage block.
  }
  if (!session.isCurrent()) return;
  summary = data && data.status !== 'unavailable' ? data : null;
  generation++;
  mount();
}

export const subscriptionUsage = {refresh};
