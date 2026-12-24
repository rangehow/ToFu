/** Shared project and reader presentation. Only marked excerpts enter translation. */
import '../../styles/application/03-paper-guide-prose.css';
import type { createTranslateEndpoints } from '../../api/endpoint-registry/translate';
import { featureRegistry } from '../../feature-registry';
import { _i18nLang, t, UI_LANGUAGES } from '../../i18n';
import { createButton } from '../../ui';
import { loadKatex } from '../../vendor-runtime';
import type { PaperManuscriptOverview } from './project-overview-client';

// Protect escaped currency, literal code and complete TeX spans before cleaning prose.
const literal = /`[^`\n]+`|\\\$|\$\$[\s\S]+?\$\$|\$(?:\\.|[^$\\\n])+\$|\\\([\s\S]+?\\\)|\\\[[\s\S]+?\\\]|\\begin\{(equation\*?|align\*?)\}[\s\S]+?\\end\{\1\}/g;

export function formatGuideProse(raw: string | null | undefined): string {
  if (!raw) return '';
  const parts: string[] = [];
  const masked = raw.replace(/\u0000/g, '').replace(literal, span => {
    if (/^\$\s+\$$/.test(span)) return ' · ';
    parts.push(span);
    return '\u0000';
  });
  let i = 0;
  return masked
    .replace(/^(?:table|figure)\*?\[[!htbpH]+\]\s*/i, '')
    .replace(/^(?:itemize|enumerate|alltt)\s+/i, '')
    .replace(/([A-Za-z0-9.])\\\s+/g, '$1 ')
    .replace(/\\[,;:!]|~/g, ' ')
    .replace(/\\([{}%_&#])/g, '$1')
    .replace(/\s+/g, ' ').replace(/\s+([,.;:!?])/g, '$1').trim()
    .replace(/\u0000/g, () => parts[i++] ?? '');
}

function paint(node: HTMLElement, text: string): void {
  node.replaceChildren();
  let offset = 0;
  for (const match of text.matchAll(literal)) {
    const raw = match[0];
    node.append(text.slice(offset, match.index));
    offset = match.index + raw.length;
    if (raw.startsWith('`') || raw === '\\$') {
      node.append(raw === '\\$' ? '$' : raw.slice(1, -1));
      continue;
    }
    const display = raw.startsWith('$$') || raw.startsWith('\\[') || Boolean(match[1]);
    const width = raw.startsWith('$') && !display ? 1 : 2;
    const tex = match[1]
      ? raw.replace(/\\(begin|end)\{equation\*?\}/g, '').replace(/\{align\*?\}/g, '{aligned}')
      : raw.slice(width, -width);
    const slot = document.createElement('span');
    slot.textContent = raw;
    node.append(slot);
    void loadKatex().then(({ default: katex }) => {
      if (slot.parentElement === node) katex.render(tex, slot, { displayMode: display, trust: false, throwOnError: true });
    }).catch(() => { slot.textContent = raw; });
  }
  node.append(text.slice(offset));
}

const original = new WeakMap<HTMLElement, string>();

export function guideProse(node: HTMLElement, raw: string, translate = true): void {
  const caption = /^(Fig(?:ure)?\.?|Table) (\d+): (.+)$/i.exec(raw);
  if (caption) {
    const key = caption[1]!.toLowerCase() === 'table' ? 'paper.fastRead.tableLabel' : 'paper.fastRead.figureLabel';
    node.textContent = t(key, { index: caption[2]! }) + ' · ';
    node = node.appendChild(document.createElement('span'));
  }
  const text = formatGuideProse(caption?.[3] ?? raw);
  if (translate) {
    node.classList.add('paper-guide-prose');
    original.set(node, text);
  }
  paint(node, text);
}

interface ReadingLanguage {
  translated?: boolean;
  cache: Map<string, string>;
}
const languages = new WeakMap<PaperManuscriptOverview, Map<string, ReadingLanguage>>();

function readingLanguage(ms: PaperManuscriptOverview): ReadingLanguage {
  const byLanguage = languages.get(ms) ?? new Map<string, ReadingLanguage>();
  languages.set(ms, byLanguage);
  const state = byLanguage.get(_i18nLang) ?? { cache: new Map<string, string>() };
  byLanguage.set(_i18nLang, state);
  return state;
}

type Translator = ReturnType<typeof createTranslateEndpoints>;

/** The existing /translate protocol preserves <nt> content. Check every boundary
 * and literal before accepting a batch so two different claims can never swap. */
async function translateExcerpts(api: Translator, entries: string[], targetLang: string, signal: AbortSignal): Promise<string[]> {
  const protectedTokens: string[] = [];
  const protect = (value: string) => {
    const id = protectedTokens.push(value);
    return '<nt>⟦' + id + '⟧</nt>';
  };
  const paths = /(?:[\w.-]+\/)*[\w.-]+\.(?:tex|ltx|bib|log|pdf|svg|png|jpg)\b|<\/?(?:nt|notranslate)>|__TOFU_NT_\d+__|⟦\d+⟧/gi;
  const protectedPattern = new RegExp(literal.source + '|' + paths.source, 'gi');
  const text = entries.map(value => protect('') + value.replace(protectedPattern, protect)).join('\n');
  const result = await api.run({ text, targetLang, sourceLang: 'auto' }, { signal });
  signal.throwIfAborted();
  if (result._status === 413 && entries.length > 1) {
    const split = Math.floor(entries.length / 2);
    return (await Promise.all([entries.slice(0, split), entries.slice(split)]
      .map(group => translateExcerpts(api, group, targetLang, signal)))).flat();
  }
  if (!result._ok || typeof result.translated !== 'string') throw new Error('translation unavailable');
  let seen = 0;
  const restored = result.translated.replace(/⟦(\d+)⟧/g, (_, id: string) => {
    if (Number(id) !== ++seen) throw new Error('translation order changed');
    return protectedTokens[seen - 1] || '\u0000';
  });
  const [prefix, ...values] = restored.split('\u0000').map(part => part.trim());
  if (seen !== protectedTokens.length || prefix || values.length !== entries.length || values.some(value => !value)) {
    throw new Error('incomplete translation');
  }
  return values;
}

/** A render owns its request. Language choice and exact-text hits follow the
 * same manuscript snapshot across tabs, including the project → reader handoff. */
export function mountGuideLanguage(
  host: HTMLElement, toolbar: HTMLElement, ms: PaperManuscriptOverview, signal: AbortSignal,
  automatic: boolean, onChange?: () => void,
): void {
  const target = UI_LANGUAGES.find(lang => lang.code === _i18nLang) ?? UI_LANGUAGES[0];
  const state = readingLanguage(ms);
  const nodes = new Map<HTMLElement, string>();
  for (const node of host.querySelectorAll<HTMLElement>('.paper-guide-prose')) {
    const value = original.get(node);
    if (!value) continue;
    const prose = value.replace(literal, '');
    if (!/\p{L}/u.test(prose) || (target.code === 'zh' && /\p{Script=Han}/u.test(prose) && !/\p{Script=Latin}/u.test(prose))) continue;
    nodes.set(node, value);
  }
  if (!nodes.size) { toolbar.remove(); return; }
  const api = (featureRegistry.Api as { translate?: Translator } | undefined)?.translate;
  const status = document.createElement('span');
  status.setAttribute('role', 'status');
  let request: AbortController | undefined;
  const source = createButton({ label: t('paper.translationOriginal'), variant: 'ghost', size: 'sm', onClick: () => select(false) });
  const translated = createButton({ label: target.name, variant: 'ghost', size: 'sm', onClick: () => select(true) });
  const retry = createButton({ label: t('paper.retry'), variant: 'secondary', size: 'sm', onClick: () => select(true) });
  source.dataset.guideLanguage = 'original';
  translated.dataset.guideLanguage = 'translation';
  toolbar.classList.add('paper-guide-language');
  const label = document.createElement('span');
  label.textContent = t('paper.fastRead.excerpts');
  toolbar.append(label, translated, source, status, retry);
  signal.addEventListener('abort', () => request?.abort(), { once: true });

  function select(enabled: boolean, initial = false): void {
    if (signal.aborted) return;
    if (!initial) state.translated = enabled;
    request?.abort();
    status.textContent = '';
    retry.hidden = true;
    translated.setAttribute('aria-pressed', String(enabled));
    source.setAttribute('aria-pressed', String(!enabled));
    const missing = new Set<string>();
    for (const [node, value] of nodes) {
      const cached = enabled && state.cache.get(value);
      if (cached) paint(node, cached);
      else if (!initial) paint(node, value);
      if (enabled && !cached) missing.add(value);
    }
    onChange?.();
    if (!missing.size) return;
    const entries = [...missing];
    request = new AbortController();
    const current = request.signal;
    status.textContent = t('paper.reviewTranslating');
    const job = Promise.resolve().then(() => {
      current.throwIfAborted();
      if (!api?.run) throw new Error('translation unavailable');
      return translateExcerpts(api, entries, target.code, current);
    });
    void job.then(values => {
      if (current.aborted) return;
      entries.forEach((key, i) => state.cache.set(key, values[i]!));
      for (const [node, value] of nodes) if (missing.has(value)) paint(node, state.cache.get(value)!);
      status.textContent = '';
      onChange?.();
    }).catch(() => {
      if (current.aborted) return;
      status.textContent = t('paper.fastRead.translationFailed');
      retry.hidden = false;
    });
  }
  select(state.translated ?? (target.code === 'zh' && (automatic || state.cache.size > 0)), true);
}
