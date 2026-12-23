/**
 * Shared clipboard write helper with safe `execCommand('copy')` fallback for
 * non-secure HTTP contexts and sandboxed webviews.
 */

export async function copyTextToClipboard(
  text: string,
  doc: Document | null = typeof document !== 'undefined' ? document : null,
): Promise<boolean> {
  const nav = doc?.defaultView?.navigator ?? (typeof navigator !== 'undefined' ? navigator : undefined);
  if (nav?.clipboard?.writeText) {
    try {
      await nav.clipboard.writeText(text);
      return true;
    } catch {
      // Fall through to legacy textarea copy when clipboard API is blocked.
    }
  }
  if (!doc || !doc.body) return false;
  const previousFocus = doc.activeElement as HTMLElement | null;
  let area: HTMLTextAreaElement | null = null;
  try {
    area = doc.createElement('textarea');
    area.value = text;
    area.setAttribute('readonly', 'true');
    area.style.position = 'fixed';
    area.style.opacity = '0';
    area.style.pointerEvents = 'none';
    doc.body.appendChild(area);
    area.select();
    return typeof doc.execCommand === 'function' ? doc.execCommand('copy') : false;
  } catch {
    return false;
  } finally {
    area?.remove();
    if (previousFocus?.isConnected && typeof previousFocus.focus === 'function') {
      try { previousFocus.focus({ preventScroll: true }); } catch { /* The copy verdict is final. */ }
    }
  }
}
