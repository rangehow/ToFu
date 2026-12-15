/** Owner-scoped book positions loaded when the portfolio is opened. */

import type { TradingHolding, TradingHoldingClearSelection } from './api/endpoint-registry/trading';
import { newIdempotencyKey } from './api/transport';
import { ApiError } from './api/errors';
import { readBrowserStorage, removeBrowserStorage, writeBrowserStorage } from './core/browser-storage';
import { t } from './i18n';
import { mountTradingAssetSearch } from './trading-asset-search';
import type { TradingPluginApiHostV1 } from './trading-plugin-host';

export function mountTradingHoldings(root: HTMLElement, host: TradingPluginApiHostV1, refreshJournal?: () => Promise<void>): void {
  const details = root.querySelector<HTMLDetailsElement>('#tradingPortfolio');
  const status = root.querySelector<HTMLElement>('#tradingPortfolioStatus');
  const content = root.querySelector<HTMLElement>('#tradingPortfolioContent');
  const cashForm = root.querySelector<HTMLFormElement>('#tradingPortfolioCashForm');
  const cash = cashForm?.querySelector<HTMLInputElement>('#tradingPortfolioCash');
  const save = cashForm?.querySelector<HTMLButtonElement>('button');
  const rows = root.querySelector<HTMLTableSectionElement>('#tradingPortfolioRows');
  const clear = root.querySelector<HTMLButtonElement>('#tradingClearHoldings');
  const clearStatus = root.querySelector<HTMLElement>('#tradingClearHoldingsStatus');
  const editor = root.querySelector<HTMLDetailsElement>('#tradingHoldingEditor');
  const editorLabel = editor?.querySelector('summary');
  const holdingForm = root.querySelector<HTMLFormElement>('#tradingAddHolding');
  const saveHolding = holdingForm?.querySelector<HTMLButtonElement>('button[type="submit"]');
  const cancelEdit = root.querySelector<HTMLButtonElement>('#tradingCancelHoldingEdit');
  const symbol = holdingForm?.querySelector<HTMLInputElement>('input[name="symbol"]');
  const assetName = holdingForm?.querySelector<HTMLInputElement>('input[name="asset_name"]');
  if (!details || !status || !content || !cashForm || !cash || !save || !rows
      || !editor || !editorLabel || !holdingForm || !saveHolding || !cancelEdit || !symbol || !assetName) return;

  const toggleAssetSearch = mountTradingAssetSearch(editor, host, (asset) => {
    if (symbol.readOnly) return;
    symbol.value = asset.code;
    assetName.value = asset.name;
    holdingForm.querySelector<HTMLInputElement>('input[name="shares"]')?.focus();
  });

  let pending: AbortController | null = null;
  let cashVersion: string | null = null;
  let pendingHolding: { input: string; key: string } | null = null;
  let editing: TradingHolding | null = null;
  const clearStorageKey = 'tofu.trading.clear:' + window.location.pathname;
  let clearKey = readBrowserStorage(clearStorageKey, 'session');
  let clearSelection: TradingHoldingClearSelection[] | null = null;
  let holdingsSnapshot: TradingHolding[] = [];
  const updateClear = (): void => {
    if (!clear) return;
    const label = clearKey ? 'trading.resumeClearHoldings' : 'trading.clearHoldings';
    clear.dataset.i18n = label;
    clear.textContent = t(label);
    clear.disabled = pending !== null || (!clearKey && holdingsSnapshot.length === 0);
  };
  const resetClear = (): void => {
    clearKey = null;
    clearSelection = null;
    removeBrowserStorage(clearStorageKey, 'session');
  };
  const pendingRemovals = new Map<string, string>();
  const setEditing = (holding: TradingHolding | null): void => {
    editing = holding;
    pendingHolding = null;
    holdingForm.reset();
    symbol.readOnly = holding !== null;
    assetName.readOnly = holding !== null;
    toggleAssetSearch(holding === null);
    cancelEdit.hidden = holding === null;
    const label = holding ? 'context.edit' : 'trading.addHolding';
    editorLabel.setAttribute('data-i18n', label);
    editorLabel.textContent = t(label);
    if (holding) {
      for (const name of ['symbol', 'asset_name', 'shares', 'buy_price', 'buy_date', 'note'] as const) {
        const input = holdingForm.querySelector<HTMLInputElement>(`input[name="${name}"]`);
        if (input) input.value = String(holding[name]);
      }
      editor.open = true;
      holdingForm.querySelector<HTMLInputElement>('input[name="shares"]')?.focus();
    }
  };
  const removeHolding = async (holding: TradingHolding): Promise<void> => {
    if (pending || !window.confirm(t('trading.confirmRemoveHolding'))) return;
    const identity = holding.id + ':' + holding.version;
    const key = pendingRemovals.get(identity) ?? newIdempotencyKey();
    pendingRemovals.set(identity, key);
    const controller = new AbortController();
    pending = controller;
    status.textContent = '';
    let accepted = false;
    try {
      await host.api.trading.removeHolding(holding.id, holding.version, key, controller.signal);
      if (controller.signal.aborted) return;
      pendingRemovals.delete(identity);
      if (editing?.id === holding.id) setEditing(null);
      accepted = true;
    } catch (error) {
      if (!controller.signal.aborted) {
        status.textContent = error instanceof Error ? error.message : t('context.saveFailed');
      }
    } finally {
      if (pending === controller) pending = null;
    }
    if (accepted) await Promise.all([load(), refreshJournal?.()]);
  };

  const load = async (): Promise<void> => {
    pending?.abort();
    if (!details.open) return;
    const controller = new AbortController();
    pending = controller;
    content.hidden = true;
    holdingsSnapshot = [];
    updateClear();
    status.textContent = t('compactionViewer.loading');
    try {
      const result = await host.api.trading.holdings(controller.signal);
      if (controller.signal.aborted) return;
      holdingsSnapshot = result.holdings;
      cash.value = String(result.available_cash);
      cashVersion = result.cash_version;
      save.disabled = false;
      const doc = rows.ownerDocument;
      const fragment = doc.createDocumentFragment();
      for (const holding of result.holdings) {
        const row = doc.createElement('tr');
        const fields = [
          [holding.symbol, holding.asset_name].filter(Boolean).join(' '),
          String(holding.shares),
          String(holding.buy_price),
          holding.buy_date,
          holding.note,
        ];
        for (const value of fields) {
          const cell = doc.createElement('td');
          cell.textContent = value || '—';
          row.append(cell);
        }
        const actions = doc.createElement('td');
        const edit = doc.createElement('button');
        edit.type = 'button';
        edit.disabled = !holding.version;
        edit.textContent = t('context.edit');
        edit.addEventListener('click', () => {
          if (!pending) setEditing(holding);
        });
        const remove = doc.createElement('button');
        remove.type = 'button';
        remove.disabled = !holding.version;
        remove.textContent = t('common.remove');
        remove.addEventListener('click', () => void removeHolding(holding));
        actions.append(edit, remove);
        row.append(actions);
        fragment.append(row);
      }
      rows.replaceChildren(fragment);
      status.textContent = result.holdings.length === 0 ? t('trading.empty') : '';
      content.hidden = false;
    } catch (error) {
      if (controller.signal.aborted) return;
      status.textContent = error instanceof Error ? error.message : t('context.loadFailed');
    } finally {
      if (pending === controller) pending = null;
      updateClear();
    }
  };

  clear?.addEventListener('click', async () => {
    if (pending || !clearStatus) return;
    if (!clearKey) {
      if (!holdingsSnapshot.length || !window.confirm(t('trading.confirmClearHoldings', {count: holdingsSnapshot.length}))) return;
      clearSelection = holdingsSnapshot.map(holding => ({holding_id: holding.id, expected_version: holding.version}));
      clearKey = newIdempotencyKey();
      writeBrowserStorage(clearStorageKey, clearKey, 'session');
    }
    const controller = new AbortController();
    pending = controller;
    updateClear();
    clearStatus.textContent = t('compactionViewer.loading');
    try {
      const result = await host.api.trading.clearHoldings(clearSelection, clearKey, controller.signal);
      if (controller.signal.aborted) return;
      resetClear();
      setEditing(null);
      clearStatus.textContent = t('trading.clearHoldingsResult', {deleted: result.deleted, conflicts: result.conflicts.length});
    } catch (error) {
      if (controller.signal.aborted) return;
      if (error instanceof ApiError && error.status === 404 && error.code === 'trading_holding_clear_not_found') resetClear();
      clearStatus.textContent = error instanceof Error ? error.message : t('context.saveFailed');
      return;
    } finally {
      if (pending === controller) pending = null;
      updateClear();
    }
    await Promise.all([load(), refreshJournal?.()]);
  });

  cashForm.addEventListener('submit', (event) => {
    event.preventDefault();
    if (pending || cashVersion === null || !cash.value) return;
    const controller = new AbortController();
    pending = controller;
    save.disabled = true;
    status.textContent = '';
    void host.api.trading.setCash(cash.value, cashVersion, controller.signal).then((saved) => {
      if (controller.signal.aborted) return;
      cash.value = String(saved.cash);
      cashVersion = saved.version;
    }).catch((error: unknown) => {
      if (!controller.signal.aborted) {
        status.textContent = error instanceof Error ? error.message : t('context.saveFailed');
      }
    }).finally(() => {
      if (pending === controller) {
        pending = null;
        save.disabled = false;
      }
    });
  });
  const submitHolding = async (): Promise<void> => {
    if (pending) return;
    const createsJournalEntry = editing === null;
    const fields = new FormData(holdingForm);
    const text = (name: string) => String(fields.get(name) ?? '');
    const position = {
      shares: Number(text('shares')), buy_price: Number(text('buy_price')),
      buy_date: text('buy_date'), note: text('note'),
    };
    const addPayload = { symbol: text('symbol').trim(), asset_name: text('asset_name'), ...position };
    const input = JSON.stringify(editing ? [editing.id, editing.version, position] : addPayload);
    if (pendingHolding?.input !== input) pendingHolding = { input, key: newIdempotencyKey() };
    const controller = new AbortController();
    pending = controller;
    saveHolding.disabled = true;
    cancelEdit.disabled = true;
    status.textContent = '';
    let accepted = false;
    try {
      if (editing) {
        await host.api.trading.editHolding(editing.id, position, editing.version, pendingHolding.key, controller.signal);
      } else {
        await host.api.trading.addHolding(addPayload, pendingHolding.key, controller.signal);
      }
      if (controller.signal.aborted) return;
      setEditing(null);
      accepted = true;
    } catch (error) {
      if (!controller.signal.aborted) {
        status.textContent = error instanceof Error ? error.message : t('context.saveFailed');
      }
    } finally {
      saveHolding.disabled = false;
      cancelEdit.disabled = false;
      if (pending === controller) pending = null;
    }
    if (accepted) await Promise.all([load(), createsJournalEntry ? refreshJournal?.() : undefined]);
  };
  holdingForm.addEventListener('submit', (event) => {
    event.preventDefault();
    void submitHolding();
  });
  cancelEdit.addEventListener('click', () => setEditing(null));
  updateClear();
  details.addEventListener('toggle', () => void load());
  window.addEventListener('pagehide', () => pending?.abort());
  if (details.open) void load();
}
