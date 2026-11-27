/** Per-person deliverables journal for the office brief. The explicit conversation + project
 * address owns first-page and pagination reads. Project hints coalesce; a push reconnect retires
 * an old transport before reading again, since it may never settle after a disconnected server.
 * Panel close, replacement, user cancellation and disposal retire their requests; late results
 * cannot publish. Rendering never starts retries. Entry point: createJournals. */
import { t } from '../../i18n';
import { appendDeliverables, type LeadDeliverable, type LeadDeliverablePage } from '../lead-deliverables/model';
import type { DeliverablesSource } from './live';

export type JournalStatus = 'loading' | 'ok' | 'error' | 'unavailable';
export interface Journal {
  status: JournalStatus;
  items: ReadonlyArray<LeadDeliverable>;
  /** Board task titles as the lead's board displays them (its translation), by task key. */
  taskTitles: ReadonlyMap<string, string>;
  nextCursor: string | null;
  loadingMore: boolean;
  /** Why the last first-page read failed, in words the owner can act on ('' unless status is 'error'). */
  error: string;
}

interface Entry {
  id: string; path: string; journal: Journal; pages: number;
  first: AbortController | null; more: AbortController | null; again: boolean; recovering: boolean;
}

const UNAVAILABLE: Journal = { status: 'unavailable', items: [], taskTitles: new Map(), nextCursor: null, loadingMore: false, error: '' };

/** The transport's failure as one short readable clause: a timeout says so, an HTTP failure names its status. */
function failureReason(error: unknown): string {
  const value = (error && typeof error === 'object' ? error : {}) as { status?: unknown; code?: unknown; message?: unknown };
  if (value.code === 'timeout') return t('err.k.timeout.chip');
  if (value.code === 'network' || value.code === 'aborted') return t('err.k.network.chip');
  if (typeof value.status === 'number' && value.status > 0) return `HTTP ${value.status}`;
  if (typeof value.message === 'string' && value.message.trim()) return value.message.trim().slice(0, 160);
  return '';
}

function titlesOf(page: LeadDeliverablePage, previous: ReadonlyMap<string, string>): Map<string, string> {
  const titles = new Map(previous);
  for (const task of page.tasks) titles.set(task.key, task.translation?.title || task.title);
  return titles;
}

export function createJournals(source: DeliverablesSource | undefined, onChange: () => void) {
  const entries = new Map<string, Entry>();
  const keyOf = (id: string, path: string) => JSON.stringify([id, path]);
  let disposed = false;
  const request = <T>(read: () => Promise<T>): Promise<T> => {
    try { return read(); } catch (error) { return Promise.reject(error); }
  };
  const current = (id: string, entry: Entry) => !disposed && entries.get(keyOf(id, entry.path)) === entry;
  function stopMore(entry: Entry) {
    entry.more?.abort(); entry.more = null;
    if (entry.journal.loadingMore) entry.journal = { ...entry.journal, loadingMore: false };
  }
  function readFirst(id: string, entry: Entry, replace = false) {
    if (!source || !current(id, entry)) return;
    // Duplicate reconnect notifications join the recovery already underway;
    // only the pre-reconnect request is superseded, never each new attempt.
    if (entry.first && (!replace || entry.recovering)) { entry.again = true; return; }
    if (entry.first) { entry.first.abort(); entry.first = null; entry.again = false; }
    entry.recovering = replace;
    stopMore(entry);
    const controller = new AbortController();
    entry.first = controller;
    const valid = () => current(id, entry) && entry.first === controller && !controller.signal.aborted;
    void request(() => source.read(id, entry.path, null, controller.signal)).then(page => {
      if (!valid()) return;
      // A page request started during this refresh belongs to its old cursor.
      stopMore(entry);
      const extended = entry.pages > 1;
      const oldest = page.items.length ? page.items[page.items.length - 1].createdAt : Infinity;
      entry.journal = {
        status: 'ok',
        items: appendDeliverables(page.items, extended ? entry.journal.items.filter(item => item.createdAt <= oldest) : []),
        taskTitles: titlesOf(page, entry.journal.taskTitles),
        nextCursor: extended ? entry.journal.nextCursor : page.nextCursor,
        loadingMore: false,
        error: '',
      };
      entry.pages = Math.max(entry.pages, 1);
    }, error => {
      if (valid()) entry.journal = { ...entry.journal, status: 'error', error: failureReason(error) };
    }).finally(() => {
      if (!valid()) return;
      entry.first = null; entry.recovering = false;
      onChange();
      if (entry.again) { entry.again = false; readFirst(id, entry); }
    });
  }

  const release = source?.subscribe((conversationId, reason) => {
    for (const entry of entries.values()) {
      if (!conversationId || entry.id === conversationId) readFirst(entry.id, entry, reason === 'reconnect');
    }
  });

  return {
    /** The journal of one exact address, read on first ask. */
    get(conversationId: string, projectPath: string): Journal {
      if (!source) return UNAVAILABLE;
      const key = keyOf(conversationId, projectPath);
      let entry = entries.get(key);
      if (!entry) {
        entry = { id: conversationId, path: projectPath, pages: 0, first: null, more: null, again: false, recovering: false,
          journal: { status: 'loading', items: [], taskTitles: new Map(), nextCursor: null, loadingMore: false, error: '' } };
        entries.set(key, entry);
        readFirst(conversationId, entry);
      }
      return entry.journal;
    },
    /** Retry only a failed first page; an idle render never retries it. */
    retry(conversationId: string, projectPath: string) {
      const entry = entries.get(keyOf(conversationId, projectPath));
      if (!entry || entry.journal.status !== 'error') return;
      entry.journal = { ...entry.journal, status: 'loading', error: '' };
      onChange();
      readFirst(conversationId, entry, true);
    },
    /** A person may stop a slow first read without pretending it succeeded. */
    cancel(conversationId: string, projectPath: string) {
      const entry = entries.get(keyOf(conversationId, projectPath));
      if (!entry || entry.journal.status !== 'loading') return;
      entry.first?.abort(); entry.first = null; entry.again = false; entry.recovering = false;
      entry.journal = { ...entry.journal, status: 'error', error: t('err.k.aborted.chip') };
      onChange();
    },
    /** Append the next older page while its cursor and scope still belong to this entry. */
    more(conversationId: string, projectPath: string) {
      const entry = entries.get(keyOf(conversationId, projectPath));
      const cursor = entry?.journal.nextCursor;
      if (!source || !entry || !cursor || entry.more) return;
      const controller = new AbortController(); entry.more = controller;
      entry.journal = { ...entry.journal, loadingMore: true };
      onChange();
      const valid = () => current(conversationId, entry) && entry.more === controller && !controller.signal.aborted;
      void request(() => source.read(conversationId, entry.path, cursor, controller.signal)).then(page => {
        if (!valid()) return;
        entry.journal = { ...entry.journal, items: appendDeliverables(entry.journal.items, page.items),
          taskTitles: titlesOf(page, entry.journal.taskTitles), nextCursor: page.nextCursor };
        entry.pages += 1;
      }, () => undefined).finally(() => {
        if (!valid()) return;
        entry.more = null;
        entry.journal = { ...entry.journal, loadingMore: false };
        onChange();
      });
    },
    /** Stop work for a closed panel; keep a settled journal as a warm first paint. */
    close(conversationId: string, projectPath: string) {
      const key = keyOf(conversationId, projectPath);
      const entry = entries.get(key);
      if (!entry) return;
      entry.first?.abort(); entry.first = null; entry.again = false; entry.recovering = false; stopMore(entry);
      if (entry.journal.status === 'loading') entries.delete(key);
    },
    dispose() {
      disposed = true;
      release?.();
      for (const entry of entries.values()) { entry.first?.abort(); entry.more?.abort(); }
      entries.clear();
    },
  };
}
export type Journals = ReturnType<typeof createJournals>;
