/**
 * Shared presenter, classifier, prose sanitizer, and manuscript picker for
 * project-bound papers.
 *
 * Consumed by `project-paper-showcase.ts`, `fast-read-guide.ts`, `library.ts`,
 * and `session.ts` so every surface agrees on:
 *  - How a project's manuscripts split into distinct real papers (equal
 *    first-class citizens, never demoting Paper #2/#3), same-paper revisions /
 *    build copies, and auxiliary standalone figures / venue templates.
 *  - Honest, readable display titles and relative directory hints (never raw
 *    absolute filesystem paths like `/mnt/...`).
 *  - Clean display prose with broken LaTeX stripping artifacts normalized and
 *    redundant bullets deduplicated against step summaries.
 *  - Deduplicated, severity-sorted review/check issues.
 *  - Lazy, abort-safe PDF & raster figure preview mounting.
 */
import { t } from '../../i18n';
import { formatGuideProse } from './guide-prose';
import { createDisclosureSummary } from '../../ui/disclosure';
import { iconHtml } from '../../icons';
import {
  getCachedPdfThumbnail,
  renderPdfCoverThumbnail,
  resolvePaperAssetUrl,
  type PaperCheckIssue,
  type PaperManuscriptOverview,
  type PaperProjectOverview,
  type PaperVisualAsset,
  type ReadingGuideStep,
} from './project-overview-client';

export type ManuscriptBucket = 'paper' | 'revision' | 'auxiliary';

export interface ClassifiedPaperGroup {
  /** Canonical representative for this distinct real paper. */
  primary: PaperManuscriptOverview;
  /** Same-paper build variants, anonymous copies, or generated duplicates. */
  variants: PaperManuscriptOverview[];
}

export interface ClassifiedProjectManuscripts {
  /** Distinct real standalone papers in this project. */
  papers: ClassifiedPaperGroup[];
  /** Revision/snapshot copies that did not match a parent paper group. */
  orphanRevisions: PaperManuscriptOverview[];
  /** Standalone TikZ/figure `.tex`, vendor/style examples, and empty snippets. */
  auxiliary: PaperManuscriptOverview[];
  /** Best default manuscript when nothing is explicitly selected yet. */
  defaultManuscript: PaperManuscriptOverview | null;
  /** Total entries returned by the backend. */
  totalCount: number;
}

export interface ManuscriptDisplay {
  /** Human-readable title (verbatim backend title when non-generic). */
  title: string;
  /** Short relative directory or filename cue (never an absolute host path). */
  pathHint: string;
  /** Short variant label (e.g. `main_icml`, `anonymous_submission`). */
  variantLabel: string;
  /** True when the backend title fell back to a generic folder name. */
  isGenericTitle: boolean;
}

const STEP_TITLE_KEYS = {
  problem_and_claims: 'paper.fastRead.stepProblem',
  method_and_figures: 'paper.fastRead.stepMethod',
  results_and_tables: 'paper.fastRead.stepResults',
  recent_iteration: 'paper.fastRead.stepChanges',
  open_review_items: 'paper.fastRead.stepReview',
} as const;

type StepTitleKey = (typeof STEP_TITLE_KEYS)[keyof typeof STEP_TITLE_KEYS];

const GENERIC_TITLES = new Set([
  'paper',
  'main',
  'manuscript',
  'draft',
  'tex',
  'src',
  'source',
  'doc',
  'docs',
  'document',
  'article',
  'figures',
  'figure',
  'figs',
  'fig',
  'style',
  'styles',
  'template',
  'templates',
  'anonymous_submission',
  'anonymized',
  'submission',
  'icml',
  'icml2025',
  'icml2026',
  'icml2027',
  'acl',
  'acl2025',
  'acl2026',
  'acl2027',
  'emnlp',
  'neurips',
  'iclr',
  'cvpr',
  'aaai',
]);

const GENERIC_DIR_SEGMENTS = new Set(['paper', 'papers', 'src', 'tex', 'docs', 'doc', 'main']);

const EXPLICIT_AUXILIARY_KINDS = new Set([
  'figure',
  'figures',
  'standalone_figure',
  'template',
  'style',
  'example',
  'auxiliary',
  'aux',
  'helper',
  'snippet',
  'fragment',
  'vendor',
]);

const EXPLICIT_REVISION_KINDS = new Set([
  'revision',
  'variant',
  'duplicate',
  'snapshot',
  'copy',
  'anonymous',
  'anonymous_submission',
  'supplementary_copy',
  'build_copy',
  'archive',
]);

const EXPLICIT_PAPER_KINDS = new Set(['paper', 'manuscript', 'primary', 'standalone']);

const FIGURE_DIR_RE = /(?:^|\/)(?:figures|figs|fig|tikz|plots|diagrams|images|img|charts)(?:\/|$)/i;
const TEMPLATE_DIR_RE = /(?:^|\/)(?:vendor|third[_-]?party|node_modules|style|styles|template|templates)(?:\/|$)/i;
const TEMPLATE_FILE_RE = /^(?:example_paper|sample[_-]?paper|template|neurips_template|icml_template|acl_latex|main_template)\.(?:tex|pdf)$/i;
const REVISION_DIR_RE = /(?:^|\/)(?:anonymous_submission|anonymized|camera[_-]?ready[_-]?copy|submission[_-]?copy|backup|backups|snapshots?|archive|archived|old|tmp|temp|scratch)(?:\/|$)/i;
const SUPP_GENERATED_RE = /(?:^|\/)(?:supplementary|supp)\/(?:out|build|dist|export|exports)(?:\/|$)/i;
const BUILD_COPY_DIR_RE = /(?:^|\/)(?:out|build|dist|artifacts)\/(?:analysis|paper|papers|manuscript|tex)(?:\/|$)/i;
const VARIANT_SUFFIX_RE = /[_-](?:icml|acl|emnlp|neurips|iclr|cvpr|aaai|arxiv|camera|ready|anon|anonymous|blind|baseline|v\d+|rev\d+|draft|old|copy|bak|backup|final|short|long|full|cr)$/i;

export function normalizeRelPath(raw: string | null | undefined): string {
  if (!raw) return '';
  let cleaned = raw.trim().replace(/\\/g, '/').replace(/^\.\//, '');
  // Never leak absolute host filesystem paths into visible UI.
  if (cleaned.startsWith('/') || /^[A-Za-z]:\//.test(cleaned)) {
    const parts = cleaned.split('/').filter(Boolean);
    cleaned = parts.slice(-2).join('/');
  }
  return cleaned;
}

export function splitRelPath(raw: string | null | undefined): { dir: string; base: string; stem: string } {
  const rel = normalizeRelPath(raw);
  if (!rel) return { dir: '', base: '', stem: '' };
  const idx = rel.lastIndexOf('/');
  const dir = idx >= 0 ? rel.slice(0, idx) : '';
  const base = idx >= 0 ? rel.slice(idx + 1) : rel;
  const dot = base.lastIndexOf('.');
  const stem = dot > 0 ? base.slice(0, dot) : base;
  return { dir, base, stem };
}

export function isGenericPaperTitle(raw: string | null | undefined): boolean {
  const trimmed = (raw || '').trim();
  if (!trimmed) return true;
  const lower = trimmed.toLowerCase();
  if (GENERIC_TITLES.has(lower)) return true;
  if (/^paper[_-]?\d+$/i.test(lower)) return true;
  if (/^main(?:[_-][a-z0-9]+)?$/i.test(lower)) return true;
  return false;
}

function abstractFingerprint(text: string | null | undefined): string {
  if (!text) return '';
  return text.toLowerCase().replace(/\s+/g, ' ').trim().slice(0, 220);
}

function titleFingerprint(title: string | null | undefined): string {
  if (!title || isGenericPaperTitle(title)) return '';
  return title.toLowerCase().replace(/[^a-z0-9\u4e00-\u9fff]+/g, ' ').trim();
}

function humanizeToken(token: string): string {
  const clean = token.trim().replace(/[_-]+/g, ' ').replace(/\s+/g, ' ');
  if (!clean) return '';
  if (/^(?:icml|acl|emnlp|neurips|iclr|cvpr|aaai|c4l|pdf|tex|llm|rl|qa)\d*$/i.test(clean)) {
    return clean.toUpperCase();
  }
  return clean.charAt(0).toUpperCase() + clean.slice(1);
}

function explicitBucket(ms: PaperManuscriptOverview): ManuscriptBucket | null {
  if (ms.is_auxiliary === true) return 'auxiliary';
  for (const raw of [ms.category, ms.role, ms.kind]) {
    if (!raw) continue;
    const key = raw.trim().toLowerCase();
    if (EXPLICIT_AUXILIARY_KINDS.has(key)) return 'auxiliary';
    if (EXPLICIT_REVISION_KINDS.has(key)) return 'revision';
    if (EXPLICIT_PAPER_KINDS.has(key)) return 'paper';
  }
  return null;
}

export function classifyManuscriptBucket(ms: PaperManuscriptOverview): ManuscriptBucket {
  const explicit = explicitBucket(ms);
  if (explicit) return explicit;

  const rel = normalizeRelPath(ms.main_tex_path || ms.pdf_rel_path);
  const { dir, base } = splitRelPath(rel);
  const sectionCount = ms.sections?.length ?? 0;

  // Standalone figure PDFs/TikZ files (e.g. paper/acl2027/figures/fig1.tex)
  if (FIGURE_DIR_RE.test(dir) && sectionCount <= 2 && ms.citation_count === 0 && ms.page_count <= 2) {
    return 'auxiliary';
  }
  // Vendor / venue style example templates
  if (TEMPLATE_DIR_RE.test(dir) || TEMPLATE_FILE_RE.test(base)) {
    return 'auxiliary';
  }
  // Tiny unstructured 1-page fragment (no sections, figures, tables, citations, abstract)
  if (
    sectionCount === 0
    && ms.figure_count === 0
    && ms.table_count === 0
    && ms.citation_count === 0
    && !ms.abstract_text?.trim()
    && ms.page_count <= 1
  ) {
    return 'auxiliary';
  }
  // Anonymous submissions, backups, and generated supplementary/build output copies
  if (REVISION_DIR_RE.test(dir) || SUPP_GENERATED_RE.test(rel) || BUILD_COPY_DIR_RE.test(rel)) {
    return 'revision';
  }
  return 'paper';
}

function canonicalRank(ms: PaperManuscriptOverview, primaryId: string | null): number {
  const { base } = splitRelPath(ms.main_tex_path || ms.pdf_rel_path);
  let score = 0;
  if (primaryId && ms.id === primaryId) score += 1000;
  const verdict = ms.submission_readiness?.verdict;
  if (verdict === 'green') score += 500;
  else if (verdict === 'amber') score += 200;
  if (ms.submission_readiness?.multi_model_panel?.accepted_ccfa === true) score += 200;
  if (ms.compile_status === 'compiled') score += 300;
  else if (ms.compile_status === 'building') score += 150;
  if (!isGenericPaperTitle(ms.title)) score += 200;
  if (base.toLowerCase() === 'main.tex' || base.toLowerCase() === 'main.pdf') score += 80;
  if (!ms.pdf_is_stale && ms.compile_status === 'compiled') score += 40;
  if (ms.page_count > 1) score += 30;
  if (ms.bib_entry_count > 0) score += 10;
  return score;
}

function areSameDirVariants(a: PaperManuscriptOverview, b: PaperManuscriptOverview): boolean {
  const pa = splitRelPath(a.main_tex_path || a.pdf_rel_path);
  const pb = splitRelPath(b.main_tex_path || b.pdf_rel_path);
  if (pa.dir !== pb.dir) return false;

  const absA = abstractFingerprint(a.abstract_text);
  const absB = abstractFingerprint(b.abstract_text);
  if (absA && absA.length >= 60 && absA === absB) return true;

  const tA = titleFingerprint(a.title);
  const tB = titleFingerprint(b.title);
  if (tA && tA === tB) return true;

  const stemA = pa.stem.toLowerCase();
  const stemB = pb.stem.toLowerCase();
  if (stemA && stemB && stemA !== stemB) {
    const baseA = stemA.replace(VARIANT_SUFFIX_RE, '');
    const baseB = stemB.replace(VARIANT_SUFFIX_RE, '');
    if (baseA && baseA === baseB) return true;
  }
  return false;
}

function findMatchingPaperGroup(
  rev: PaperManuscriptOverview,
  groups: ClassifiedPaperGroup[],
): ClassifiedPaperGroup | null {
  const revAbs = abstractFingerprint(rev.abstract_text);
  const revTitle = titleFingerprint(rev.title);
  const revParts = splitRelPath(rev.main_tex_path || rev.pdf_rel_path);
  const revLeafDir = revParts.dir.split('/').filter(Boolean).pop()?.toLowerCase() || '';

  // 1. Exact non-trivial abstract match (e.g. anonymous_submission or supplementary copy)
  if (revAbs && revAbs.length >= 60) {
    const byAbs = groups.find(g => abstractFingerprint(g.primary.abstract_text) === revAbs);
    if (byAbs) return byAbs;
  }
  // 2. Exact non-generic title match
  if (revTitle) {
    const byTitle = groups.find(g => titleFingerprint(g.primary.title) === revTitle);
    if (byTitle) return byTitle;
  }
  // 3. Ancestor directory match (e.g. paper/anonymous_submission/main.tex -> paper/main.tex)
  if (revParts.dir) {
    const byAncestor = groups.find(g => {
      const gDir = splitRelPath(g.primary.main_tex_path || g.primary.pdf_rel_path).dir;
      return Boolean(gDir) && revParts.dir.startsWith(`${gDir}/`);
    });
    if (byAncestor) return byAncestor;
  }
  // 4. Matching leaf folder name with similar word count (e.g. .../allocation/main.tex)
  if (revLeafDir && !GENERIC_DIR_SEGMENTS.has(revLeafDir) && rev.word_count > 0) {
    const byDir = groups.find(g => {
      const gLeaf = splitRelPath(g.primary.main_tex_path || g.primary.pdf_rel_path)
        .dir.split('/').filter(Boolean).pop()?.toLowerCase() || '';
      if (gLeaf !== revLeafDir) return false;
      const ratio = Math.min(g.primary.word_count, rev.word_count) / Math.max(g.primary.word_count, rev.word_count, 1);
      return ratio >= 0.7;
    });
    if (byDir) return byDir;
  }
  return null;
}

/**
 * Partition a project's manuscripts into distinct real papers, grouped
 * same-paper revisions/variants, and auxiliary files (TikZ figures, templates).
 */
export function classifyProjectManuscripts(overview: PaperProjectOverview): ClassifiedProjectManuscripts {
  const list = Array.isArray(overview.manuscripts) ? overview.manuscripts : [];
  const rawPapers: PaperManuscriptOverview[] = [];
  const rawRevisions: PaperManuscriptOverview[] = [];
  const auxiliary: PaperManuscriptOverview[] = [];

  for (const ms of list) {
    const bucket = classifyManuscriptBucket(ms);
    if (bucket === 'auxiliary') auxiliary.push(ms);
    else if (bucket === 'revision') rawRevisions.push(ms);
    else rawPapers.push(ms);
  }

  // Group same-directory build variants (e.g. main.tex + main_icml.tex) into one paper group
  const clusters: PaperManuscriptOverview[][] = [];
  for (const ms of rawPapers) {
    const match = clusters.find(cluster => cluster.some(existing => areSameDirVariants(existing, ms)));
    if (match) match.push(ms);
    else clusters.push([ms]);
  }

  const indexById = new Map(list.map((m, idx) => [m.id, idx]));
  const papers: ClassifiedPaperGroup[] = clusters.map(cluster => {
    const sorted = [...cluster].sort((a, b) => (
      canonicalRank(b, overview.primary_manuscript_id) - canonicalRank(a, overview.primary_manuscript_id)
      || (indexById.get(a.id) ?? 0) - (indexById.get(b.id) ?? 0)
    ));
    return { primary: sorted[0], variants: sorted.slice(1) };
  });

  // Sort real papers: primary group first, then compiled before source_only, then backend order
  papers.sort((a, b) => {
    const aIsPrimary = a.primary.id === overview.primary_manuscript_id
      || a.variants.some(v => v.id === overview.primary_manuscript_id);
    const bIsPrimary = b.primary.id === overview.primary_manuscript_id
      || b.variants.some(v => v.id === overview.primary_manuscript_id);
    if (aIsPrimary !== bIsPrimary) return aIsPrimary ? -1 : 1;
    const aCompiled = a.primary.compile_status === 'compiled' ? 1 : 0;
    const bCompiled = b.primary.compile_status === 'compiled' ? 1 : 0;
    if (aCompiled !== bCompiled) return bCompiled - aCompiled;
    return (indexById.get(a.primary.id) ?? 0) - (indexById.get(b.primary.id) ?? 0);
  });

  const orphanRevisions: PaperManuscriptOverview[] = [];
  for (const rev of rawRevisions) {
    const parent = findMatchingPaperGroup(rev, papers);
    if (parent) parent.variants.push(rev);
    else orphanRevisions.push(rev);
  }

  const defaultManuscript = papers[0]?.primary
    ?? orphanRevisions[0]
    ?? auxiliary[0]
    ?? null;

  return {
    papers,
    orphanRevisions,
    auxiliary,
    defaultManuscript,
    totalCount: list.length,
  };
}

/** Find the paper group containing `manuscriptId` (either as primary or variant). */
export function findPaperGroupForManuscript(
  classified: ClassifiedProjectManuscripts,
  manuscriptId: string,
): ClassifiedPaperGroup | null {
  return classified.papers.find(
    g => g.primary.id === manuscriptId || g.variants.some(v => v.id === manuscriptId),
  ) ?? null;
}

/**
 * Produce an honest, disambiguated display title and relative path hint.
 * Never fabricates a title; returns `ms.title` verbatim when non-generic.
 */
export function formatManuscriptDisplay(
  ms: PaperManuscriptOverview,
  projectName = '',
): ManuscriptDisplay {
  const rel = normalizeRelPath(ms.main_tex_path || ms.pdf_rel_path);
  const { dir, base, stem } = splitRelPath(rel);
  const rawTitle = (ms.title || '').trim();
  const generic = isGenericPaperTitle(rawTitle);
  const bucket = classifyManuscriptBucket(ms);

  const variantLabel = (() => {
    if (stem && stem.toLowerCase() !== 'main') return base || stem;
    const parts = dir.split('/').filter(Boolean);
    return parts.length >= 2 ? parts.slice(-2).join('/') : (dir || base || rawTitle || ms.id);
  })();

  if (bucket === 'auxiliary') {
    return {
      title: stem || base || rawTitle || ms.id,
      pathHint: dir || rel,
      variantLabel,
      isGenericTitle: generic,
    };
  }

  if (!generic) {
    return {
      title: rawTitle,
      pathHint: dir || rel,
      variantLabel,
      isGenericTitle: false,
    };
  }

  // Generic folder-name fallback (e.g. "paper", "paper3", "icml2027"): build an
  // honest label from its meaningful directory segments / file stem.
  const segments = dir.split('/').filter(Boolean);
  const meaningful = segments.filter(s => !GENERIC_DIR_SEGMENTS.has(s.toLowerCase()));
  let title = '';
  if (stem && stem.toLowerCase() !== 'main') {
    title = meaningful.length ? `${meaningful.join(' / ')} · ${stem}` : stem;
  } else if (meaningful.length) {
    title = meaningful.map(humanizeToken).join(' / ');
  } else if (rawTitle && !/^paper$/i.test(rawTitle)) {
    title = humanizeToken(rawTitle);
  } else if (projectName) {
    title = ms.venue_hint ? `${projectName} (${ms.venue_hint})` : projectName;
  } else {
    title = rawTitle || stem || t('paper.untitled');
  }

  return {
    title,
    pathHint: rel || dir,
    variantLabel,
    isGenericTitle: true,
  };
}

/** Build the honest headline for a sidebar/card project summary item. */
export function formatProjectSummaryTitle(
  summary: { title: string; project_name: string },
): { primary: string; secondary: string } {
  const raw = (summary.title || '').trim();
  const proj = (summary.project_name || '').trim();
  if (!raw || isGenericPaperTitle(raw) || raw.toLowerCase() === proj.toLowerCase()) {
    return { primary: proj || raw || t('paper.untitled'), secondary: '' };
  }
  return { primary: raw, secondary: proj };
}

export function localizedGuideStepTitle(step: ReadingGuideStep): string {
  const key = STEP_TITLE_KEYS[step.id as keyof typeof STEP_TITLE_KEYS] as StepTitleKey | undefined;
  return key ? t(key) : step.title;
}

export function compileStatusLabel(ms: PaperManuscriptOverview): string {
  switch (ms.compile_status) {
    case 'compiled':
      return ms.page_count > 0
        ? t('paper.showcase.statusCompiled', { pages: ms.page_count })
        : t('paper.showcase.statusCompiledNoPages');
    case 'building':
      return t('paper.showcase.statusBuilding');
    case 'error':
      return t('paper.showcase.statusError');
    default:
      return t('paper.showcase.statusSourceOnly');
  }
}

export function formatCompactCount(n: number): string {
  if (n >= 1000) return `${(n / 1000).toFixed(1)}k`;
  return String(n);
}

/** Plain alternative text for image captions and native tooltips only. */
export function formatPaperProse(raw: string | null | undefined): string {
  return formatGuideProse(raw)
    .replace(/\\[()[\]]/g, '')
    .replace(/\$\$([^$]+)\$\$|\$([^$]+)\$/g, (_, block, inline) => block ?? inline);
}

function proseNormKey(text: string): string {
  return text.toLowerCase().replace(/[^a-z0-9\u4e00-\u9fff]+/g, ' ').trim();
}

const INSPECTABLE_SOURCE_RE = /\.(?:tex|ltx|bib|log)$/i;

/** Return true only when `rawPath` names a real file (not a directory like `paper3/acl2027/`). */
export function isInspectableSourceFile(rawPath: string | null | undefined): boolean {
  if (!rawPath) return false;
  const trimmed = rawPath.trim();
  if (!trimmed || trimmed.endsWith('/') || trimmed.endsWith('\\')) return false;
  return !/^(?:[\\/]|[A-Za-z]:)|(?:^|[\\/])\.\.(?:[\\/]|$)/.test(trimmed)
    && INSPECTABLE_SOURCE_RE.test(trimmed);
}

export function formatShortSourceLoc(rawPath: string | null | undefined, line?: number | null): string {
  const rel = normalizeRelPath(rawPath);
  if (!rel) return '';
  const { base } = splitRelPath(rel);
  const label = base || rel;
  return line && line > 0 ? `${label}:${line}` : label;
}

const NOISY_LOG_BULLET_RE = /^\[(?:added|modified|deleted)\]\s+(?:results|logs|checkpoints|runs|outputs?)\/.*\.log\b/i;

export type SubmissionVerdict = 'green' | 'amber' | 'red' | 'unknown';

/**
 * Backend-projected submission readiness. The browser never derives the verdict
 * from raw checks: a missing readiness block renders as explicitly unknown.
 */
export function submissionVerdictState(ms: PaperManuscriptOverview): {
  verdict: SubmissionVerdict;
  tone: 'good' | 'warn' | 'bad' | 'unknown';
  label: string;
} {
  const verdict = ms.submission_readiness?.verdict;
  switch (verdict) {
    case 'green':
      return { verdict, tone: 'good', label: t('paper.submission.verdictGreen') };
    case 'amber':
      return { verdict, tone: 'warn', label: t('paper.submission.verdictAmber') };
    case 'red':
      return { verdict, tone: 'bad', label: t('paper.submission.verdictRed') };
    default:
      return { verdict: 'unknown', tone: 'unknown', label: t('paper.submission.verdictUnknown') };
  }
}

export function submissionOverrideActive(ms: PaperManuscriptOverview): boolean {
  return Boolean(ms.submission_readiness?.user_override?.force_submit);
}

/** A rating is reviewer text. Only an explicit source-check verdict earns a pass. */
export function paperCheckStatus(ms: PaperManuscriptOverview) {
  const health = ms.check_health;
  if (health.open_blocker_count > 0) {
    return { tone: 'bad', label: t('paper.showcase.healthBlockers', { count: health.open_blocker_count }) };
  }
  if (ms.compile_status === 'error') return { tone: 'bad', label: t('paper.showcase.statusError') };
  if (health.warning_count > 0) {
    return { tone: 'warn', label: t('paper.showcase.healthWarnings', { count: health.warning_count }) };
  }
  if (health.passed_checks !== true) return { tone: 'warn', label: t('toolCard.check.unknown') };
  return { tone: 'good', label: t('paper.showcase.healthPass') };
}

export function emptyChecksLabel(ms: PaperManuscriptOverview): string {
  const status = paperCheckStatus(ms);
  return status.tone === 'good' ? t('paper.fastRead.noIssues') : status.label;
}

/**
 * Clean and deduplicate a reading-guide step's summary and bullet list.
 * Drops bullets identical to the summary and separates noisy `.log` entries in
 * `recent_iteration` when there are more informative paper edits.
 */
export function presentGuideStep(step: ReadingGuideStep, ms?: PaperManuscriptOverview): {
  summary: string;
  bullets: string[];
} {
  let summary = formatGuideProse(step.summary);
  if (ms && step.id === 'open_review_items') {
    const counts = [
      ms.check_health.open_blocker_count && t('paper.showcase.healthBlockers', { count: ms.check_health.open_blocker_count }),
      ms.check_health.warning_count && t('paper.showcase.healthWarnings', { count: ms.check_health.warning_count }),
    ].filter(Boolean);
    return {
      summary: counts.join(' · ') || emptyChecksLabel(ms),
      bullets: [],
    };
  }
  if (ms && step.id === 'recent_iteration') {
    const { changed_files: files, recent_commits: commits } = ms.recent_changes;
    return {
      summary: files.length ? t('paper.fastRead.changedFiles', { count: files.length })
        : commits[0]?.summary || t('paper.fastRead.noRecentChanges'),
      bullets: commits.slice(files.length ? 0 : 1).map(commit => commit.summary),
    };
  }
  if (step.status === 'empty') return { summary: t('paper.fastRead.noExcerpt'), bullets: [] };
  const cleanedBullets: string[] = [];
  const seen = new Set<string>();

  const summaryKey = proseNormKey(summary);
  if (summaryKey) seen.add(summaryKey);

  const rawBullets = Array.isArray(step.bullets) ? step.bullets : [];
  const nonLog = step.id === 'recent_iteration'
    ? rawBullets.filter(b => !NOISY_LOG_BULLET_RE.test(b.trim()))
    : rawBullets;
  const sourceBullets = nonLog.length > 0 ? nonLog : rawBullets;

  for (const raw of sourceBullets) {
    const cleaned = formatGuideProse(raw);
    if (!cleaned) continue;
    const key = proseNormKey(cleaned);
    if (!key || seen.has(key) || (step.id === 'problem_and_claims' && summaryKey.includes(key))) continue;
    seen.add(key);
    cleanedBullets.push(cleaned);
  }

  // Only synthesize an "empty" summary when there are neither summary nor bullets.
  if (!summary && cleanedBullets.length === 0) {
    if (step.id === 'recent_iteration') summary = t('paper.fastRead.noRecentChanges');
    else if (step.id === 'open_review_items') summary = ms ? emptyChecksLabel(ms) : t('toolCard.check.unknown');
  }

  return {
    summary,
    bullets: cleanedBullets,
  };
}

const SEVERITY_ORDER: Record<string, number> = {
  error: 0,
  warning: 1,
  info: 2,
};

export function severityRank(severity: string | null | undefined): number {
  const key = (severity || '').trim().toLowerCase();
  return key in SEVERITY_ORDER ? SEVERITY_ORDER[key] : 3;
}

/** Deduplicate identical check/review issues and sort error -> warning -> info. */
export function normalizeCheckIssues(issues: readonly PaperCheckIssue[]): PaperCheckIssue[] {
  const seen = new Set<string>();
  const unique: PaperCheckIssue[] = [];
  for (const issue of issues) {
    const key = [
      (issue.severity || '').toLowerCase(),
      (issue.code || '').trim(),
      proseNormKey(issue.message || ''),
      normalizeRelPath(issue.source_file),
      issue.line ?? '',
    ].join('|');
    if (seen.has(key)) continue;
    seen.add(key);
    unique.push(issue);
  }
  unique.sort((a, b) => (
    severityRank(a.severity) - severityRank(b.severity)
    || (a.page_hint ?? Number.MAX_SAFE_INTEGER) - (b.page_hint ?? Number.MAX_SAFE_INTEGER)
    || (a.source_file || '').localeCompare(b.source_file || '')
    || (a.line ?? Number.MAX_SAFE_INTEGER) - (b.line ?? Number.MAX_SAFE_INTEGER)
  ));
  return unique;
}

export function isPdfAssetUrl(rawUrl: string | null | undefined): boolean {
  if (!rawUrl) return false;
  try {
    const parsed = new URL(rawUrl, 'http://local.invalid');
    if (/\.pdf$/i.test(parsed.pathname)) return true;
    const fileParam = parsed.searchParams.get('file') || parsed.searchParams.get('path') || '';
    if (/\.pdf$/i.test(fileParam)) return true;
  } catch {
    // fall through to simple suffix test
  }
  return /\.pdf(?:$|[?&#])/i.test(rawUrl);
}

function paintVisualFallback(stage: HTMLElement, asset: PaperVisualAsset, label: string, compact: boolean): void {
  stage.replaceChildren();
  stage.dataset.previewState = 'fallback';
  const wrap = document.createElement('span');
  wrap.className = compact ? 'pps-fig-thumb-fallback' : 'pfr-gallery-table-mark';
  const glyph = document.createElement('span');
  glyph.className = 'paper-visual-fallback-icon';
  glyph.setAttribute('aria-hidden', 'true');
  glyph.innerHTML = iconHtml(asset.kind === 'table' ? 'fileSheet' : 'image', compact ? 16 : 22);
  wrap.append(glyph);
  if (!compact) {
    const text = document.createElement('span');
    text.textContent = label;
    wrap.append(text);
  }
  stage.append(wrap);
}

/**
 * Mount a figure preview inside `stage` — supports raster images with `onerror`
 * fallback and lazy `pdf.js` page-1 rendering for vector `.pdf` figures.
 */
export function mountVisualAssetPreview(
  stage: HTMLElement,
  asset: PaperVisualAsset,
  options: {
    label: string;
    widthPx: number;
    compact?: boolean;
    eager?: boolean;
    signal?: AbortSignal;
    revision?: string | number | null;
    observer?: IntersectionObserver | null;
    imageClassName?: string;
    onObserve?: (el: HTMLElement, start: () => void) => void;
  },
): void {
  const compact = Boolean(options.compact);
  const resolved = resolvePaperAssetUrl(asset.file_url);
  if (!resolved) {
    paintVisualFallback(stage, asset, options.label, compact);
    return;
  }

  const showImg = (src: string, isPdfMat: boolean) => {
    stage.replaceChildren();
    stage.dataset.previewState = isPdfMat ? 'pdf' : 'image';
    const img = document.createElement('img');
    if (options.imageClassName) img.className = options.imageClassName;
    img.src = src;
    img.alt = formatPaperProse(asset.caption) || options.label;
    img.loading = 'lazy';
    img.addEventListener('error', () => {
      paintVisualFallback(stage, asset, options.label, compact);
    }, { once: true });
    stage.append(img);
  };

  if (asset.previewable && !isPdfAssetUrl(resolved)) {
    showImg(resolved, false);
    return;
  }

  if (isPdfAssetUrl(resolved)) {
    const cached = getCachedPdfThumbnail(resolved, options.revision);
    if (cached) {
      showImg(cached, true);
      return;
    }
    paintVisualFallback(stage, asset, options.label, compact);
    const startRender = () => {
      if (options.signal?.aborted || !stage.isConnected) return;
      stage.dataset.previewState = 'loading';
      void renderPdfCoverThumbnail(resolved, options.widthPx, options.signal, options.revision).then(dataUrl => {
        if (options.signal?.aborted || !stage.isConnected) return;
        if (dataUrl) showImg(dataUrl, true);
        else stage.dataset.previewState = 'fallback';
      });
    };
    if (options.eager || !options.onObserve) startRender();
    else options.onObserve(stage, startRender);
    return;
  }

  paintVisualFallback(stage, asset, options.label, compact);
}

/** Create a clean, disposable IntersectionObserver registry for lazy PDF renders. */
export function createLazyVisibilityTrigger(signal: AbortSignal): {
  observe(el: HTMLElement, callback: () => void): void;
  dispose(): void;
} {
  const callbacks = new WeakMap<Element, () => void>();
  let observer: IntersectionObserver | null = null;
  if (typeof IntersectionObserver === 'function') {
    observer = new IntersectionObserver(
      entries => {
        for (const entry of entries) {
          if (!entry.isIntersecting) continue;
          const cb = callbacks.get(entry.target);
          callbacks.delete(entry.target);
          observer?.unobserve(entry.target);
          if (cb && !signal.aborted) cb();
        }
      },
      { rootMargin: '160px 0px' },
    );
  }
  const dispose = () => {
    observer?.disconnect();
    observer = null;
  };
  signal.addEventListener('abort', dispose, { once: true });
  return {
    observe(target, callback) {
      if (signal.aborted) return;
      if (!observer) {
        callback();
        return;
      }
      callbacks.set(target, callback);
      observer.observe(target);
    },
    dispose,
  };
}

/** Build the quiet single-line dot-separated stats string (skipping zeros). */
export function formatQuietStats(ms: PaperManuscriptOverview): string[] {
  const parts: string[] = [];
  if (ms.page_count > 0) parts.push(t('paper.showcase.pagesCount', { count: ms.page_count }));
  if (ms.figure_count > 0) parts.push(t('paper.showcase.figuresCount', { count: ms.figure_count }));
  if (ms.table_count > 0) parts.push(t('paper.showcase.tablesCount', { count: ms.table_count }));
  if (ms.citation_count > 0) parts.push(t('paper.showcase.citationsCount', { count: ms.citation_count }));
  if (ms.word_count > 0) parts.push(t('paper.showcase.wordsCount', { count: formatCompactCount(ms.word_count) }));
  return parts;
}

export interface ManuscriptPickerOptions {
  overview: PaperProjectOverview;
  classified: ClassifiedProjectManuscripts;
  activeId: string;
  onSelect(manuscriptId: string): void;
  signal: AbortSignal;
  /** Compact button style when embedded inside the single-row Coordinator strip. */
  compact?: boolean;
  /** Render the trigger showing the active paper title instead of `1/N`. */
  showTitle?: boolean;
}

/**
 * Reusable accessible dropdown picker grouping a project's manuscripts into:
 *  - Real Papers (with inline search when > 6)
 *  - Grouped same-paper revisions & copies (and orphan revisions)
 *  - Collapsed auxiliary figures & templates disclosure
 */
export function createManuscriptPicker(options: ManuscriptPickerOptions): HTMLElement {
  const { overview, classified, activeId, onSelect, signal } = options;
  const activeMs = overview.manuscripts.find(m => m.id === activeId) ?? classified.defaultManuscript;
  const activeGroupIdx = classified.papers.findIndex(
    g => g.primary.id === activeMs?.id || g.variants.some(v => v.id === activeMs?.id),
  );

  const wrap = document.createElement('div');
  wrap.className = `paper-ms-picker${options.compact ? ' paper-ms-picker--compact' : ''}`;

  const trigger = document.createElement('button');
  trigger.type = 'button';
  trigger.className = 'paper-ms-picker-trigger';
  trigger.setAttribute('aria-haspopup', 'listbox');
  trigger.setAttribute('aria-expanded', 'false');
  trigger.setAttribute('aria-label', t('paper.showcase.switchPaper'));

  if (options.showTitle && activeMs) {
    const display = formatManuscriptDisplay(activeMs, overview.project_name);
    const dot = document.createElement('span');
    dot.className = 'paper-status-dot';
    dot.dataset.status = activeMs.compile_status;
    dot.setAttribute('aria-hidden', 'true');
    const titleSpan = document.createElement('span');
    titleSpan.className = 'paper-ms-picker-title';
    titleSpan.textContent = display.title;
    trigger.append(dot, titleSpan);
    if (classified.papers.length > 1 && activeGroupIdx >= 0) {
      const counter = document.createElement('span');
      counter.className = 'paper-ms-picker-counter';
      counter.textContent = `${activeGroupIdx + 1}/${classified.papers.length}`;
      trigger.append(counter);
    }
    trigger.title = display.pathHint ? `${display.title} · ${display.pathHint}` : display.title;
  } else {
    const label = document.createElement('span');
    label.className = 'paper-ms-picker-label';
    label.textContent = activeGroupIdx >= 0 && classified.papers.length > 0
      ? `${activeGroupIdx + 1} / ${classified.papers.length}`
      : t('paper.showcase.switchPaper');
    trigger.append(label);
    trigger.title = t('paper.showcase.switchPaper');
  }

  const chevron = document.createElement('span');
  chevron.className = 'paper-ms-picker-chevron';
  chevron.setAttribute('aria-hidden', 'true');
  chevron.innerHTML = iconHtml('chevronDown', 13);
  trigger.append(chevron);

  const popover = document.createElement('div');
  popover.className = 'paper-ms-picker-popover';
  popover.setAttribute('role', 'dialog');
  popover.setAttribute('aria-label', t('paper.showcase.switchPaper'));
  popover.hidden = true;

  let query = '';

  const buildOptionRow = (
    ms: PaperManuscriptOverview,
    extra: { indent?: boolean; variantCount?: number } = {},
  ): HTMLButtonElement => {
    const display = formatManuscriptDisplay(ms, overview.project_name);
    const selected = ms.id === activeMs?.id;
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = `paper-ms-option${extra.indent ? ' is-variant' : ''}`;
    btn.setAttribute('role', 'option');
    btn.setAttribute('aria-selected', String(selected));
    btn.dataset.manuscriptId = ms.id;
    btn.dataset.active = String(selected);
    btn.title = display.pathHint ? `${display.title} — ${display.pathHint}` : display.title;

    const dot = document.createElement('span');
    dot.className = 'paper-status-dot';
    dot.dataset.status = ms.compile_status;
    dot.setAttribute('aria-hidden', 'true');

    const body = document.createElement('span');
    body.className = 'paper-ms-option-body';
    const titleEl = document.createElement('span');
    titleEl.className = 'paper-ms-option-title';
    titleEl.textContent = extra.indent ? display.variantLabel : display.title;
    body.append(titleEl);

    const metaParts = [
      ms.venue_hint || '',
      ms.page_count > 0 ? t('paper.showcase.pagesCount', { count: ms.page_count }) : '',
      display.pathHint || '',
      extra.variantCount ? `+${extra.variantCount}` : '',
    ].filter(Boolean);
    if (metaParts.length) {
      const metaEl = document.createElement('span');
      metaEl.className = 'paper-ms-option-meta';
      metaEl.textContent = metaParts.join(' · ');
      body.append(metaEl);
    }

    btn.append(dot, body);
    if (selected) {
      const check = document.createElement('span');
      check.className = 'paper-ms-option-check';
      check.setAttribute('aria-hidden', 'true');
      check.innerHTML = iconHtml('check', 14);
      btn.append(check);
    }

    btn.addEventListener('click', () => {
      close();
      if (ms.id !== activeMs?.id) onSelect(ms.id);
    });
    return btn;
  };

  const renderMenu = () => {
    popover.replaceChildren();
    const q = query.trim().toLowerCase();
    const matches = (ms: PaperManuscriptOverview): boolean => {
      if (!q) return true;
      const d = formatManuscriptDisplay(ms, overview.project_name);
      return d.title.toLowerCase().includes(q)
        || d.pathHint.toLowerCase().includes(q)
        || (ms.venue_hint || '').toLowerCase().includes(q)
        || (ms.main_tex_path || '').toLowerCase().includes(q);
    };

    if (classified.papers.length > 6 || classified.totalCount > 12) {
      const searchWrap = document.createElement('div');
      searchWrap.className = 'paper-ms-search-wrap';
      const input = document.createElement('input');
      input.type = 'search';
      input.className = 'paper-ms-search';
      input.placeholder = t('paper.showcase.searchPapers');
      input.value = query;
      input.addEventListener('input', () => {
        query = input.value;
        renderListBody();
      });
      searchWrap.append(input);
      popover.append(searchWrap);
    }

    const listBody = document.createElement('div');
    listBody.className = 'paper-ms-picker-body';
    popover.append(listBody);

    const renderListBody = () => {
      listBody.replaceChildren();
      const filteredGroups = classified.papers.filter(
        g => matches(g.primary) || g.variants.some(matches),
      );
      const filteredOrphans = classified.orphanRevisions.filter(matches);
      const filteredAux = classified.auxiliary.filter(matches);

      if (filteredGroups.length) {
        const head = document.createElement('div');
        head.className = 'paper-ms-group-head';
        head.textContent = t('paper.showcase.papersCount', { count: filteredGroups.length });
        listBody.append(head);

        const groupList = document.createElement('div');
        groupList.setAttribute('role', 'listbox');
        groupList.className = 'paper-ms-group-list';
        for (const group of filteredGroups) {
          groupList.append(buildOptionRow(group.primary, { variantCount: group.variants.length }));
          const matchingVariants = q ? group.variants.filter(matches) : [];
          for (const v of matchingVariants) {
            groupList.append(buildOptionRow(v, { indent: true }));
          }
        }
        listBody.append(groupList);
      }

      if (filteredOrphans.length) {
        const details = document.createElement('details');
        details.className = 'paper-ms-disclosure';
        details.open = Boolean(q) || filteredOrphans.some(r => r.id === activeMs?.id);
        details.append(createDisclosureSummary(document, `${t('paper.showcase.revisions')} (${filteredOrphans.length})`));
        for (const rev of filteredOrphans) details.append(buildOptionRow(rev, { indent: true }));
        listBody.append(details);
      }

      if (filteredAux.length) {
        const details = document.createElement('details');
        details.className = 'paper-ms-disclosure';
        details.open = Boolean(q) || filteredAux.some(a => a.id === activeMs?.id);
        details.append(createDisclosureSummary(document, `${t('paper.showcase.otherFiles')} (${filteredAux.length})`));
        for (const aux of filteredAux) details.append(buildOptionRow(aux, { indent: true }));
        listBody.append(details);
      }

      if (!filteredGroups.length && !filteredOrphans.length && !filteredAux.length) {
        const empty = document.createElement('div');
        empty.className = 'paper-ms-empty';
        empty.textContent = t('paper.fastRead.noMatches');
        listBody.append(empty);
      }
    };

    renderListBody();
  };

  let openState = false;
  const onDocPointer = (event: Event) => {
    if (!openState) return;
    if (event.target instanceof Node && wrap.contains(event.target)) return;
    close();
  };
  const onDocKey = (event: KeyboardEvent) => {
    if (openState && event.key === 'Escape') {
      event.stopPropagation();
      close();
      trigger.focus();
    }
  };
  const detachListeners = () => {
    document.removeEventListener('mousedown', onDocPointer);
    document.removeEventListener('keydown', onDocKey);
  };
  const close = () => {
    if (!openState) return;
    openState = false;
    popover.hidden = true;
    wrap.classList.remove('is-open');
    trigger.setAttribute('aria-expanded', 'false');
    detachListeners();
  };
  const open = () => {
    if (openState || signal.aborted) return;
    openState = true;
    query = '';
    renderMenu();
    popover.hidden = false;
    wrap.classList.add('is-open');
    trigger.setAttribute('aria-expanded', 'true');
    document.addEventListener('mousedown', onDocPointer);
    document.addEventListener('keydown', onDocKey);
    const search = popover.querySelector<HTMLInputElement>('.paper-ms-search');
    if (search) queueMicrotask(() => search.focus());
  };

  signal.addEventListener('abort', detachListeners, { once: true });
  trigger.addEventListener('click', (event) => {
    event.stopPropagation();
    if (openState) close();
    else open();
  });

  wrap.append(trigger, popover);
  return wrap;
}
