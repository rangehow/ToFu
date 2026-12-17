/** Package links advertised by this Home. Rebase local paths only, leaving
 * operator-provided external origins and their paths intact. */
import {resolvePath} from '../../api/transport';

export function clientLink(raw?: string): string {
  if (typeof raw !== 'string') return '';
  const value = raw.trim();
  if (!/^(?:https?:\/\/|\/(?!\/))/i.test(value) || value.includes('\\')) return '';
  try {
    const url = new URL(value, location.href);
    if (url.username || url.password) return '';
    return value.startsWith('/') ? resolvePath(value) : url.href;
  } catch {
    return '';
  }
}
