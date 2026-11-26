/** Removal contract for the owner's delegation entry (owner decision 2026-11-26).
 *
 * The delegation is standing (docs/ROUTER.md R9). The owner removed the
 * "Act for me" entry from every lead's frontend: no disclosure, no switch and
 * no locale strings. The server's owner-only API remains the emergency
 * restore/revoke control; the browser never renders it.
 */
import { describe, expect, it } from 'vitest';
import de from '../i18n/locales/de.json';
import en from '../i18n/locales/en.json';
import fr from '../i18n/locales/fr.json';
import ja from '../i18n/locales/ja.json';
import ko from '../i18n/locales/ko.json';
import ru from '../i18n/locales/ru.json';
import zh from '../i18n/locales/zh.json';

const catalogs: Record<string, Record<string, string>> = { de, en, fr, ja, ko, ru, zh };

describe('the removed Act-for-me entry', () => {
  it('leaves no routerDelegation key in any of the seven locales', () => {
    for (const [language, catalog] of Object.entries(catalogs)) {
      expect(Object.keys(catalog).filter((key) => key.startsWith('routerDelegation.')), language).toEqual([]);
    }
  });
});
