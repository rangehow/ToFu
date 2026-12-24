/**
 * Pure projection helpers for the DDL Smart Submission Hub (`submission-hub`).
 * Handles AoE/UTC/Local deadline parsing & countdowns, OpenReview paste cards,
 * readiness tone mapping, and the `#/world` HUD deadline pill summary.
 */
import type {
  SmartVenueGroup,
  SubmissionCampaign,
  SubmissionHubData,
  SubmissionPaperItem,
  SubmissionStage,
} from '../../features/paper/submission-hub-client';

export type DeadlineTone = 'urgent' | 'soon' | 'calm' | 'overdue' | 'none';
export type VerdictTone = 'good' | 'warn' | 'bad' | 'neutral';

export const SUBMISSION_STAGES: ReadonlyArray<SubmissionStage> = [
  'drafting',
  'auditing',
  'ready',
  'packaged',
  'submitted',
  'withdrawn',
];

export const DEADLINE_TIMEZONES: ReadonlyArray<string> = [
  'AoE',
  'Asia/Shanghai',
  'UTC',
  'Local',
];

export interface CountdownView {
  label: string;
  tone: DeadlineTone;
  overdue: boolean;
  msRemaining: number;
}

export interface HudDeadlineBadge {
  label: string;
  title: string;
  tone: 'good' | 'warn' | 'bad' | 'info';
  count: number;
}

type TranslateFn = (key: string, vars?: Record<string, string | number>) => string;

export function formatDeadlineCountdown(
  deadlineMs: number | null | undefined,
  nowMs: number,
  t: TranslateFn,
): CountdownView | null {
  if (typeof deadlineMs !== 'number' || !Number.isFinite(deadlineMs) || deadlineMs <= 0) {
    return null;
  }
  const diff = deadlineMs - nowMs;
  if (diff <= 0) {
    const pastHours = Math.floor(Math.abs(diff) / 3_600_000);
    const pastDays = Math.floor(pastHours / 24);
    const label = pastDays >= 1
      ? t('paper.ddl.overdueDays', { count: pastDays })
      : t('paper.ddl.overdueHours', { count: Math.max(1, pastHours) });
    return { label, tone: 'overdue', overdue: true, msRemaining: diff };
  }
  const totalMinutes = Math.ceil(diff / 60_000);
  const days = Math.floor(totalMinutes / (60 * 24));
  const hours = Math.floor((totalMinutes % (60 * 24)) / 60);
  const minutes = totalMinutes % 60;
  let label: string;
  if (days >= 2) {
    label = t('paper.ddl.remainingDaysHours', { days, hours });
  } else if (days === 1) {
    label = t('paper.ddl.remainingDaysHours', { days: 1, hours });
  } else if (hours >= 1) {
    label = t('paper.ddl.remainingHoursMins', { hours, minutes });
  } else {
    label = t('paper.ddl.remainingMins', { minutes: Math.max(1, minutes) });
  }
  const tone: DeadlineTone = diff <= 72 * 3_600_000
    ? 'urgent'
    : diff <= 14 * 86_400_000
      ? 'soon'
      : 'calm';
  return { label, tone, overdue: false, msRemaining: diff };
}

/**
 * Convert an HTML `datetime-local` string (`YYYY-MM-DDTHH:MM`) plus a deadline
 * timezone (`AoE` = UTC-12, `UTC`, `Asia/Shanghai` = UTC+8, or `Local`) into UTC ms.
 */
export function parseDeadlineInput(raw: string, timezone: string): number | null {
  const clean = raw.trim();
  if (!clean) return null;
  const m = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2})$/.exec(clean);
  if (!m) return null;
  const year = Number(m[1]);
  const month = Number(m[2]);
  const day = Number(m[3]);
  const hour = Number(m[4]);
  const minute = Number(m[5]);
  if (timezone === 'Local') {
    const dt = new Date(year, month - 1, day, hour, minute, 0, 0);
    return Number.isFinite(dt.getTime()) ? dt.getTime() : null;
  }
  const utcBase = Date.UTC(year, month - 1, day, hour, minute, 0, 0);
  if (!Number.isFinite(utcBase)) return null;
  if (timezone === 'AoE') return utcBase + 12 * 3_600_000;
  if (timezone === 'Asia/Shanghai') return utcBase - 8 * 3_600_000;
  return utcBase;
}

/** Format a UTC epoch ms timestamp back into `YYYY-MM-DDTHH:MM` in the given timezone. */
export function formatDeadlineInputValue(ms: number | null | undefined, timezone: string): string {
  if (typeof ms !== 'number' || !Number.isFinite(ms) || ms <= 0) return '';
  const pad = (n: number) => String(n).padStart(2, '0');
  if (timezone === 'Local') {
    const d = new Date(ms);
    return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}`;
  }
  const offsetMs = timezone === 'AoE' ? -12 * 3_600_000 : timezone === 'Asia/Shanghai' ? 8 * 3_600_000 : 0;
  const d = new Date(ms + offsetMs);
  return `${d.getUTCFullYear()}-${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())}T${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())}`;
}

export function formatAbsoluteDeadline(ms: number | null | undefined, timezone: string | null | undefined): string {
  if (typeof ms !== 'number' || !Number.isFinite(ms) || ms <= 0) return '';
  const tz = timezone || 'AoE';
  const val = formatDeadlineInputValue(ms, tz).replace('T', ' ');
  return `${val} ${tz}`;
}

export function verdictTone(verdict: string | null | undefined): VerdictTone {
  switch ((verdict || '').toLowerCase()) {
    case 'green': return 'good';
    case 'amber': return 'warn';
    case 'red': return 'bad';
    default: return 'neutral';
  }
}

export function formatBytesCompact(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 B';
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
}

export function formatOpenReviewCardText(paper: SubmissionPaperItem): string {
  const lines: string[] = [
    `Title: ${paper.title}`,
  ];
  if (paper.authors.length) lines.push(`Authors: ${paper.authors.join(', ')}`);
  const venue = paper.normalized_venue?.display || paper.target_venue || paper.venue_hint;
  if (venue) lines.push(`Venue: ${venue}`);
  if (paper.abstract_text.trim()) {
    lines.push('', 'Abstract:', paper.abstract_text.trim());
  }
  return lines.join('\n');
}

export function defaultExportDirForVenue(venue: string): string {
  const slug = venue
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+|-+$/g, '') || 'submissions';
  return `~/submissions/${slug}`;
}

/**
 * Pick the most relevant compact badge for the `#/world` HUD bar:
 * 1. Nearest active (non-archived) DDL campaign (showing progress + countdown).
 * 2. Otherwise the largest assigned smart venue group (e.g. `ACL 2027 · 5`).
 * 3. Returns `null` when the user has neither campaigns nor paper projects, so
 *    non-academic users see zero extra chrome.
 */
export function selectWorldHudDeadlineBadge(
  data: SubmissionHubData | null,
  nowMs: number,
  t: TranslateFn,
): HudDeadlineBadge | null {
  if (!data) return null;
  const activeCampaigns: SubmissionCampaign[] = data.campaigns.filter(c => !c.archived);
  if (activeCampaigns.length > 0) {
    const primary = activeCampaigns[0];
    const progress = primary.target_count
      ? `${primary.collected_count}/${primary.target_count}`
      : String(primary.collected_count);
    const cd = formatDeadlineCountdown(primary.submission_deadline_ms, nowMs, t);
    const shortVenue = primary.normalized_venue?.display || primary.venue;
    const label = cd
      ? `${shortVenue} ${progress} · ${cd.label}`
      : `${shortVenue} ${progress}`;
    const tone: HudDeadlineBadge['tone'] =
      cd?.tone === 'overdue' || cd?.tone === 'urgent' || primary.blocker_count > 0
        ? 'bad'
        : primary.ready_count >= (primary.target_count ?? Math.max(1, primary.collected_count)) && primary.collected_count > 0
          ? 'good'
          : 'warn';
    const title = t('paper.ddl.hudTooltip', {
      title: primary.title,
      collected: primary.collected_count,
      ready: primary.ready_count,
      blockers: primary.blocker_count,
    });
    return { label, title, tone, count: primary.collected_count };
  }

  const assignedGroups: SmartVenueGroup[] = data.smart_venue_groups.filter(
    g => g.key !== 'unassigned' && g.paper_count > 0,
  );
  const top = assignedGroups[0] ?? data.smart_venue_groups[0];
  if (!top || top.paper_count === 0) return null;
  const tone: HudDeadlineBadge['tone'] =
    top.blocker_count > 0 ? 'warn' : top.ready_count === top.paper_count ? 'good' : 'info';
  return {
    label: t('paper.ddl.hudSmartLabel', { venue: top.venue, count: top.paper_count }),
    title: t('paper.ddl.hudSmartTooltip', {
      venue: top.venue,
      count: top.paper_count,
      ready: top.ready_count,
    }),
    tone,
    count: data.all_papers.length,
  };
}
