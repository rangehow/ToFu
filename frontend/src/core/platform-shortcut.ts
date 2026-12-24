/**
 * Platform-aware keyboard shortcut formatter shared across Command Palette,
 * Shortcuts Help, and shell tooltips (Principle 4: single authority).
 */

export type ShortcutToken = 'Mod' | 'Shift' | 'Alt' | string;

export function isMacPlatform(nav: { platform?: string; userAgent?: string; userAgentData?: { platform?: string } } | undefined = typeof navigator !== 'undefined' ? navigator : undefined): boolean {
  if (!nav) return false;
  const uaPlatform = nav.userAgentData?.platform || nav.platform || '';
  if (/mac/i.test(uaPlatform)) return true;
  return /Macintosh|Mac OS X/i.test(nav.userAgent || '');
}

export function formatShortcutKeys(tokens: readonly ShortcutToken[], isMac = isMacPlatform()): string[] {
  return tokens.map((token) => {
    if (token === 'Mod') return isMac ? '⌘' : 'Ctrl';
    if (token === 'Shift') return isMac ? '⇧' : 'Shift';
    if (token === 'Alt') return isMac ? '⌥' : 'Alt';
    return token;
  });
}

export function formatShortcut(tokens: readonly ShortcutToken[], isMac = isMacPlatform()): string {
  const keys = formatShortcutKeys(tokens, isMac);
  return isMac ? keys.join('') : keys.join('+');
}
