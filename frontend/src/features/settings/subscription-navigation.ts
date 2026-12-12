/** Settings subscription overview → detail navigation. Provider presenters still own all status and writes. */
import {brandIconHtml} from '../../core/model-brand-icons';
import {featureRegistry} from '../../feature-registry';
import {t} from '../../i18n';
import {createButton} from '../../ui';
import {setCodexAccountDetailActive, setKimiAccountDetailActive} from './oauth-accounts';
import {prepareAntigravityDetail} from './antigravity-card';
import {
  getSubscriptionDirectoryEntry, onSubscriptionDirectoryChange, preparePlanDetail,
} from './subscription-plans';
import {mountSubscriptionApiCredit, unmountSubscriptionApiCredit} from './subscription-api-credit';
import {subscriptionUsage} from './subscription-usage';
import {currentSettingsReadSession} from './panel-read-session';

const byId = (id: string) => document.getElementById(id);
let unmount: (() => void) | undefined;
let openByProvider: ((provider: string) => void) | undefined;
let pendingJumpProvider: string | null = null;

function providerIdForCard(card: HTMLElement): string {
  if (card.id === 'oauthDetailClaude') return 'claude';
  if (card.id === 'oauthDetailCodex') return 'codex';
  if (card.id === 'oauthDetailKimi') return 'kimi';
  if (card.id === 'oauthDetailAntigravity') return 'antigravity';
  if (card.dataset.planKey) return card.dataset.planKey;
  return '';
}

export function openSubscriptionDetail(provider: string): void {
  const canonical = provider === 'kimi_code'
    ? 'kimi'
    : (provider === 'opencode' || provider === 'local_cli:opencode')
      ? 'opencode_go'
      : provider === 'local_cli:antigravity'
        ? 'antigravity'
        : provider;
  if (openByProvider) {
    openByProvider(canonical);
  } else {
    pendingJumpProvider = canonical;
  }
}

(featureRegistry as unknown as {_openSubscriptionDetail?: (provider: string) => void})._openSubscriptionDetail =
  openSubscriptionDetail;

export function syncSubscriptionTab(tab: string): void {
  if (tab !== 'oauth') { unmount?.(); return; }
  if (unmount) return;
  const session = currentSettingsReadSession();
  const overview = byId('oauthSubscriptionOverview'), detail = byId('oauthSubscriptionDetail');
  const signInTiles = byId('oauthSignInTiles'), planTiles = byId('oauthPlanTiles');
  const planCards = byId('oauthPlanKeyCards'), backSlot = byId('oauthSubscriptionBack');
  if (!session?.isCurrent() || !overview || !detail || !signInTiles || !planTiles || !planCards || !backSlot) return;
  const staticCards = [...detail.querySelectorAll<HTMLElement>(':scope > [data-subscription-brand]')];
  mount({overview, detail, signInTiles, planTiles, planCards, backSlot, staticCards}, session.scope.signal);
}

interface Surface {
  overview: HTMLElement;
  detail: HTMLElement;
  signInTiles: HTMLElement;
  planTiles: HTMLElement;
  planCards: HTMLElement;
  backSlot: HTMLElement;
  staticCards: HTMLElement[];
}

type OpenDetail = (card: HTMLElement, returnTo: HTMLButtonElement) => void;

function methodLabel(method: string | undefined): string {
  if (method === 'plan_key') return t('settings.subscriptionAccountMethodKey');
  if (method === 'local_cli') return t('settings.subscriptionAccountMethodCli');
  if (method === 'local') return t('settings.subscriptionAccountMethodLocal');
  return t('settings.subscriptionAccountMethodOauth');
}

function tile(card: HTMLElement, open: OpenDetail, observer: ReturnType<typeof createMirrors>): HTMLButtonElement {
  // Cards normally mount (and publish name/status) before tiles are built.
  // Fall back to detached holders so an unmounted local_cli card still gets
  // a usable tile instead of crashing the whole directory.
  const name = card.querySelector<HTMLElement>('.oauth-provider-name') ?? (() => {
    const el = document.createElement('span');
    el.textContent = card.dataset.subscriptionBrand ?? '';
    return el;
  })();
  const status = card.querySelector<HTMLElement>('.oauth-status-badge') ?? (() => {
    const el = document.createElement('span');
    el.className = 'oauth-status-badge';
    return el;
  })();
  const button = createButton({label: name.textContent?.trim() ?? '', variant: 'ghost', wrap: true,
    onClick: () => open(card, button)});
  button.classList.add('oauth-subscription-tile');
  button.setAttribute('aria-controls', card.id);
  const icon = document.createElement('span');
  icon.className = 'oauth-subscription-icon';
  icon.setAttribute('aria-hidden', 'true');
  icon.innerHTML = brandIconHtml(card.dataset.subscriptionBrand, 24);
  const title = document.createElement('span');
  title.className = 'oauth-subscription-name';
  title.id = `${card.id}-tile-name`;
  const meta = document.createElement('span');
  meta.className = 'oauth-subscription-meta';
  const method = document.createElement('span');
  method.className = 'oauth-account-method';
  method.textContent = methodLabel(card.dataset.subscriptionMethod);
  const badge = document.createElement('span');
  badge.className = status.className;
  badge.id = `${card.id}-tile-status`;
  const creditChip = document.createElement('span');
  creditChip.className = 'oauth-tile-credit-badge';
  creditChip.hidden = true;
  const cliChip = document.createElement('span');
  cliChip.className = 'oauth-tile-cli-badge';
  cliChip.hidden = true;
  meta.append(method, badge, creditChip, cliChip);
  button.dataset.subscriptionProvider = providerIdForCard(card);
  button.setAttribute('aria-labelledby', title.id);
  button.setAttribute('aria-describedby', badge.id);
  const arrow = document.createElement('span');
  arrow.className = 'oauth-subscription-arrow';
  arrow.setAttribute('aria-hidden', 'true');
  button.replaceChildren(icon, title, meta, arrow);
  const hasActiveLocalCli = (pid: string): boolean => {
    if (pid !== 'opencode_go') return false;
    const routing = (featureRegistry as unknown as {
      _stgModelRouting?: { providers?: Array<{ provider_id?: string }> };
    })._stgModelRouting;
    return Boolean(routing?.providers?.some(p => p.provider_id === 'local_cli:opencode'));
  };
  const syncCreditChip = () => {
    const pid = providerIdForCard(card);
    const credit = pid ? getSubscriptionDirectoryEntry(pid)?.api_credit : undefined;
    if (credit?.connected) {
      creditChip.textContent = t('settings.subscriptionApiCreditTileChip');
      creditChip.hidden = false;
    } else {
      creditChip.textContent = '';
      creditChip.hidden = true;
    }
    if (pid && hasActiveLocalCli(pid)) {
      cliChip.textContent = t('settings.subscriptionCliTileChip');
      cliChip.hidden = false;
    } else {
      cliChip.textContent = '';
      cliChip.hidden = true;
    }
  };
  const sync = () => {
    title.textContent = name.textContent;
    badge.className = status.className;
    badge.textContent = status.textContent;
    syncCreditChip();
  };
  sync();
  observer.watch(status, sync);
  observer.watch(name, sync);
  return button;
}

// Subscribe only to the existing rendered name and status, never to credentials,
// details, network state, or the provider commands that publish them.
function createMirrors() {
  const copies = new WeakMap<Node, () => void>();
  const observer = new MutationObserver(mutations => {
    const affected = new Set<() => void>();
    for (const {target, type} of mutations) {
      const node = type === 'characterData' ? target.parentNode : target;
      const sync = node && copies.get(node);
      if (sync) affected.add(sync);
    }
    for (const sync of affected) sync();
  });
  return {
    watch(node: HTMLElement, sync: () => void) {
      copies.set(node, sync);
      observer.observe(node, {attributes: true, attributeFilter: ['class'], childList: true,
        characterData: true, subtree: true});
    },
    disconnect: () => observer.disconnect(),
  };
}

function hydrateProviderActions(detail: HTMLElement): void {
  // Keep the retained nodes, IDs and bound OAuth handlers. Only migrate the
  // hero buttons to the shared control styles; inline auth flows stay intact.
  for (const button of detail.querySelectorAll<HTMLButtonElement>('.oauth-provider-actions button.btn-small')) {
    const variant = button.classList.contains('btn-danger') ? 'danger'
      : button.classList.contains('btn-primary') ? 'primary' : 'secondary';
    button.className = createButton({label: '', variant, size: 'sm', wrap: true}).className;
  }
}

function mount(surface: Surface, signal: AbortSignal): void {
  const {overview, detail, signInTiles, planTiles, planCards, backSlot, staticCards} = surface;
  let selected: HTMLElement | null = null;
  let returnTo: HTMLButtonElement | null = null;
  const staticBadges = createMirrors();
  const planBadges = createMirrors();
  const scroller = overview.closest<HTMLElement>('.settings-content');
  let overviewScroll = 0;

  function unmountStandaloneCredits() {
    const claudeCredit = byId('oauthClaudeCredit');
    if (claudeCredit) unmountSubscriptionApiCredit('claude', claudeCredit);
    const agyCredit = byId('oauthAntigravityCredit');
    if (agyCredit) unmountSubscriptionApiCredit('antigravity', agyCredit);
  }

  function showOverview(focus: boolean) {
    setCodexAccountDetailActive(false);
    setKimiAccountDetailActive(false);
    unmountStandaloneCredits();
    if (selected) selected.hidden = true;
    selected = null;
    subscriptionUsage.showDetail(null);
    detail.hidden = true;
    overview.hidden = false;
    if (focus && scroller) scroller.scrollTop = overviewScroll;
    if (focus) {
      const target = returnTo?.isConnected ? returnTo : signInTiles.querySelector('button');
      target?.focus({preventScroll: true});
    }
    returnTo = null;
  }

  function open(card: HTMLElement, button: HTMLButtonElement) {
    if (!button.isConnected || !card.isConnected || overview.hidden || signal.aborted) return;
    overviewScroll = scroller?.scrollTop ?? 0;
    returnTo = button;
    selected = card;
    overview.hidden = true;
    detail.hidden = false;
    card.hidden = false;
    subscriptionUsage.showDetail(card);
    if (card.id === 'oauthDetailCodex') setCodexAccountDetailActive(true);
    if (card.id === 'oauthDetailKimi') setKimiAccountDetailActive(true);
    if (card.id === 'oauthDetailClaude') {
      const claudeCredit = byId('oauthClaudeCredit');
      if (claudeCredit) mountSubscriptionApiCredit(claudeCredit, {provider: 'claude'});
    }
    if (card.id === 'oauthDetailAntigravity') {
      prepareAntigravityDetail();
      const agyCredit = byId('oauthAntigravityCredit');
      if (agyCredit) mountSubscriptionApiCredit(agyCredit, {provider: 'antigravity'});
    }
    if (card.dataset.planKey) preparePlanDetail(card);
    if (scroller) scroller.scrollTop = 0;
    card.querySelector<HTMLElement>('.oauth-provider-name')?.focus({preventScroll: true});
  }

  function syncAllTileCreditChips() {
    for (const tileButton of [...signInTiles.querySelectorAll<HTMLButtonElement>('.oauth-subscription-tile'),
      ...planTiles.querySelectorAll<HTMLButtonElement>('.oauth-subscription-tile')]) {
      const pid = tileButton.dataset.subscriptionProvider;
      const chip = tileButton.querySelector<HTMLElement>('.oauth-tile-credit-badge');
      if (!pid || !chip) continue;
      const credit = getSubscriptionDirectoryEntry(pid)?.api_credit;
      if (credit?.connected) {
        chip.textContent = t('settings.subscriptionApiCreditTileChip');
        chip.hidden = false;
      } else {
        chip.textContent = '';
        chip.hidden = true;
      }
    }
  }

  function tryOpenProvider(provider: string) {
    const allTiles = [
      ...signInTiles.querySelectorAll<HTMLButtonElement>('.oauth-subscription-tile'),
      ...planTiles.querySelectorAll<HTMLButtonElement>('.oauth-subscription-tile'),
    ];
    const targetTile = allTiles.find(btn => btn.dataset.subscriptionProvider === provider);
    if (!targetTile) {
      pendingJumpProvider = provider;
      return;
    }
    pendingJumpProvider = null;
    const cardId = targetTile.getAttribute('aria-controls');
    const card = cardId ? byId(cardId) : null;
    if (!card) return;
    if (!overview.hidden) {
      open(card, targetTile);
    } else if (selected !== card) {
      showOverview(false);
      open(card, targetTile);
    }
  }

  openByProvider = tryOpenProvider;
  const unsubDir = onSubscriptionDirectoryChange(() => {
    syncAllTileCreditChips();
    if (pendingJumpProvider) tryOpenProvider(pendingJumpProvider);
  });

  const back = createButton({label: t('settings.oauthTitle'), variant: 'ghost', onClick: () => showOverview(true)});
  const backward = document.createElement('span');
  backward.setAttribute('aria-hidden', 'true');
  backward.textContent = '←';
  back.prepend(backward);
  backSlot.replaceChildren(back);
  hydrateProviderActions(detail);
  for (const card of staticCards) {
    const icon = card.querySelector<HTMLElement>('[data-subscription-detail-icon]');
    if (icon) icon.innerHTML = brandIconHtml(card.dataset.subscriptionBrand, 20);
  }
  const staticPlanCards = staticCards.filter(card => card.dataset.subscriptionMethod === 'plan_key');
  const signInCards = staticCards.filter(card => card.dataset.subscriptionMethod !== 'plan_key');
  signInTiles.replaceChildren(...signInCards.map(card => tile(card, open, staticBadges)));

  function syncPlans() {
    const cards = [
      ...staticPlanCards,
      ...planCards.querySelectorAll<HTMLElement>(':scope > [data-subscription-brand]'),
    ];
    const oldTile = document.activeElement;
    const focusedPlan = oldTile && planTiles.contains(oldTile) ? oldTile.getAttribute('aria-controls') : null;
    planBadges.disconnect();
    const buttons = cards.map(card => tile(card, open, planBadges));
    planTiles.replaceChildren(...buttons);
    const replacement = buttons.find(button => button.getAttribute('aria-controls') === (selected?.id ?? focusedPlan));
    if (selected && replacement) returnTo = replacement;
    if (selected && !selected.isConnected) {
      selected = cards.find(card => card.id === selected?.id) ?? null;
      returnTo = replacement ?? null;
      if (!selected) showOverview(true);
      else {
        selected.hidden = false;
        subscriptionUsage.showDetail(selected);
        if (selected.dataset.planKey) preparePlanDetail(selected);
        if (document.activeElement === document.body) {
          selected.querySelector<HTMLElement>('.oauth-provider-name')?.focus({preventScroll: true});
        }
      }
    } else if (focusedPlan) replacement?.focus({preventScroll: true});
  }
  const plans = new MutationObserver(syncPlans);
  plans.observe(planCards, {childList: true});
  syncPlans();
  syncAllTileCreditChips();
  if (pendingJumpProvider) tryOpenProvider(pendingJumpProvider);
  unmount = () => {
    showOverview(false);
    openByProvider = undefined;
    unsubDir();
    staticBadges.disconnect();
    planBadges.disconnect();
    plans.disconnect();
    signInTiles.replaceChildren();
    planTiles.replaceChildren();
    backSlot.replaceChildren();
    signal.removeEventListener('abort', unmount!);
    unmount = undefined;
  };
  signal.addEventListener('abort', unmount, {once: true});
}
