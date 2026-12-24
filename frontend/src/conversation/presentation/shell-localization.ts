/**
 * Owns localized presentation of conversation-shell titles and timestamps.
 * Durable titles remain language-neutral storage values; this module only
 * maps the historical default sentinel and the fixed titles of server-provisioned
 * role conversations at the browser boundary.
 */

import type { I18nKey } from '../../i18n';

/* The titles the server gives the conversations it provisions for a role:
 * ROUTER_TITLE (packages/tofu-channels-router/src/router), WATCHDOG_TITLE
 * (packages/tofu-channels-router/src/router) and PROJECT_ROUTER_TITLE
 * (packages/tofu-channels-router/src/router, also a human-created coordinator's title).
 * packages/tofu-channels-router/tests keeps both sides equal. */
const ROLE_TITLE_KEYS: ReadonlyMap<string, I18nKey> = new Map([
  ['Global Router', 'globalRouter.entry'],
  ['Watchdog', 'routerWatchdog.entry'],
  ['Project coordinator', 'projectCoordination.coordinator'],
]);

export function stripNoTranslateTags(text: unknown): string {
  if (typeof text !== 'string' || !text) return '';
  return text
    .replace(/<\/?notranslate>/gi, '')
    .replace(/<\/?nt>/gi, '')
    .replace(/[⟦\[\(\{【〔《「『]\s*N\s*T\s*_\s*[0-9０-９]+\s*[⟧\]\)\}】〕》」』]/gi, '');
}

/** Localize a server-provisioned role title for display.
 *
 * Unknown or custom names pass through unchanged. Before the catalog loads a
 * lookup returns its key, so the stored title remains the fallback. */
export function localizeRoleTitle(
  title: unknown,
  translate?: (key: I18nKey) => string,
): string {
  const clean = stripNoTranslateTags(title);
  const role = translate ? ROLE_TITLE_KEYS.get(clean) : undefined;
  if (!role) return clean;
  const label = translate!(role);
  return label && label !== role ? label : clean;
}

export function conversationDisplayTitle(
  title: unknown,
  localizedDefaultTitle: string,
  translate?: (key: I18nKey) => string,
): string {
  const clean = stripNoTranslateTags(title);
  const roleLabel = localizeRoleTitle(clean, translate);
  if (roleLabel !== clean) return roleLabel;
  if (clean !== 'New Chat') return clean;
  return localizedDefaultTitle && localizedDefaultTitle !== 'chat.newConversation'
    ? localizedDefaultTitle : clean;
}

export interface ConversationTimestampLabels {
  readonly date: string;
  readonly time: string;
}

export function conversationTimestampLabels(
  timestamp: unknown,
  nowTimestamp: number,
  language: string,
  todayLabel: string,
  yesterdayLabel: string,
): ConversationTimestampLabels | null {
  const value = Number(timestamp);
  if (!Number.isFinite(value) || value <= 0) return null;
  const date = new Date(value);
  const now = new Date(nowTimestamp);
  const pad = (part: number): string => String(part).padStart(2, '0');
  const time = `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
  let dateLabel: string;
  if (date.toDateString() === now.toDateString()) {
    dateLabel = todayLabel;
  } else {
    const yesterday = new Date(now);
    yesterday.setDate(yesterday.getDate() - 1);
    if (date.toDateString() === yesterday.toDateString()) {
      dateLabel = yesterdayLabel;
    } else {
      dateLabel = new Intl.DateTimeFormat(language || undefined, {
        month: 'short',
        day: 'numeric',
        ...(date.getFullYear() === now.getFullYear() ? {} : { year: 'numeric' }),
      }).format(date);
    }
  }
  return { date: dateLabel, time };
}
