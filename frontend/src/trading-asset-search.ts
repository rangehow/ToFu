/** Search the public catalogues and fill the current holding draft. */

import type { TradingAssetMatch } from './api/endpoint-registry/trading';
import { t } from './i18n';
import type { TradingPluginApiHostV1 } from './trading-plugin-host';
import { createButton } from './ui/button';

export function mountTradingAssetSearch(
  editor: HTMLElement,
  host: TradingPluginApiHostV1,
  select: (asset: TradingAssetMatch) => void,
): (enabled: boolean) => void {
  const panel = editor.querySelector<HTMLDetailsElement>('#tradingAssetSearch');
  const form = panel?.querySelector('form');
  const keyword = form?.querySelector<HTMLInputElement>('input[name="q"]');
  const status = panel?.querySelector<HTMLElement>('[role="status"]');
  const list = panel?.querySelector('ul');
  if (!panel || !form || !keyword || !status || !list) return () => {};

  let pending: AbortController | null = null;
  const search = async (term: string): Promise<void> => {
    pending?.abort();
    const controller = new AbortController();
    pending = controller;
    list.replaceChildren();
    status.textContent = t('compactionViewer.loading');
    try {
      const result = await host.api.trading.searchAssets(term, controller.signal);
      if (controller.signal.aborted) return;
      status.textContent = result.unavailable_sources.length
        ? t('trading.assetSearchPartial')
        : result.results.length ? '' : t('trading.assetSearchEmpty');
      const rows = editor.ownerDocument.createDocumentFragment();
      for (const asset of result.results) {
        const row = editor.ownerDocument.createElement('li');
        const venue = asset.market === 'fund' ? '' : ` · ${asset.market}`;
        const button = createButton({
          label: `${asset.code} · ${asset.name} · ${asset.type}${venue}`,
          variant: 'ghost',
          wrap: true,
          onClick: () => {
            panel.open = false;
            select(asset);
          },
        }, editor.ownerDocument);
        row.append(button);
        rows.append(row);
      }
      list.replaceChildren(rows);
    } catch (error) {
      if (!controller.signal.aborted) {
        status.textContent = error instanceof Error ? error.message : t('context.loadFailed');
      }
    } finally {
      if (pending === controller) pending = null;
    }
  };

  form.addEventListener('submit', (event) => {
    event.preventDefault();
    const term = keyword.value.trim();
    if (term) void search(term);
  });
  window.addEventListener('pagehide', () => pending?.abort());
  return (enabled) => {
    panel.hidden = !enabled;
    if (!enabled) {
      pending?.abort();
      panel.open = false;
      list.replaceChildren();
      status.textContent = '';
    }
  };
}
