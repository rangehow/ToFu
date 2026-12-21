/** Settings subscription overview → detail navigation. Provider presenters still own all status and writes. */
import {brandIconHtml} from '../../core/model-brand-icons';
import {featureRegistry} from '../../feature-registry';
import {t} from '../../i18n';
import {createButton} from '../../ui';
import {setCodexAccountDetailActive, setKimiAccountDetailActive} from './oauth-accounts';
import {prepareAntigravityDetail} from './antigravity-card';
import {mountExternalCliCard, mountLocalClisHub} from './external-cli-card';
import type {LifecycleScope} from '../../lifecycle';
import {
  getSubscriptionDirectoryEntry, onSubscriptionDirectoryChange, preparePlanDetail,
} from './subscription-plans';
import {mountSubscriptionApiCredit, unmountSubscriptionApiCredit} from './subscription-api-credit';
import {subscriptionUsage} from './subscription-usage';
import {currentSettingsReadSession} from './panel-read-session';
import {
  renderSubscriptionGuide, subscriptionDisplayName, subscriptionPriceHint, subscriptionTileCaption,
} from './subscription-guides';

const byId = (id: string) => document.getElementById(id);
let unmount: (() => void) | undefined;
let openByProvider: ((provider: string) => void) | undefined;
let pendingJumpProvider: string | null = null;

type DirectoryFilter = 'all' | 'connected' | 'signin' | 'plan';

function providerIdForCard(card: HTMLElement): string {
  if (card.id === 'oauthDetailClaude') return 'claude';
  if (card.id === 'oauthDetailCodex') return 'codex';
  if (card.id === 'oauthDetailKimi') return 'kimi';
  if (card.id === 'oauthDetailAntigravity') return 'antigravity';
  if (card.id === 'oauthDetailCatpaw') return 'catpaw';
  if (card.dataset.planKey) return card.dataset.planKey;
  return '';
}

function guideHostForStaticCard(card: HTMLElement): HTMLElement | null {
  if (card.id === 'oauthDetailClaude') return byId('oauthClaudeGuide');
  if (card.id === 'oauthDetailCodex') return byId('oauthCodexGuide');
  if (card.id === 'oauthDetailKimi') return byId('oauthKimiGuide');
  if (card.id === 'oauthDetailCatpaw') return byId('oauthCatpawGuide');
  return null;
}

export function openSubscriptionDetail(provider: string): void {
  const canonical = provider === 'kimi_code'
    ? 'kimi'
    : (provider === 'opencode' || provider === 'local_cli:opencode')
      ? 'opencode_go'
      : provider === 'local_cli:antigravity'
        ? 'antigravity'
        : provider === 'local_cli:command_code'
          ? 'command_code'
          : provider === 'local_cli:codex'
            ? 'codex'
            : provider === 'local_cli:claude'
              ? 'claude'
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

const LOCAL_CLI_PROVIDER_FOR_SUB: Record<string, string> = {
  opencode_go: 'local_cli:opencode',
  command_code: 'local_cli:command_code',
  codex: 'local_cli:codex',
  claude: 'local_cli:claude',
};

function hasActiveLocalCli(pid: string): boolean {
  const localProviderId = LOCAL_CLI_PROVIDER_FOR_SUB[pid];
  if (!localProviderId) return false;
  const routing = (featureRegistry as unknown as {
    _stgModelRouting?: { providers?: Array<{ provider_id?: string }> };
  })._stgModelRouting;
  return Boolean(routing?.providers?.some(p => p.provider_id === localProviderId));
}

function isTileConnected(tileButton: HTMLButtonElement): boolean {
  return tileButton.classList.contains('is-connected');
}

function tile(
  card: HTMLElement,
  open: OpenDetail,
  observer: ReturnType<typeof createMirrors>,
  onStateChange: () => void,
): HTMLButtonElement {
  const pid = providerIdForCard(card);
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
  const button = createButton({
    label: subscriptionDisplayName(pid, name.textContent?.trim() ?? ''),
    variant: 'ghost',
    wrap: true,
    onClick: () => open(card, button),
  });
  button.classList.add('oauth-subscription-tile');
  button.setAttribute('aria-controls', card.id);
  button.dataset.subscriptionProvider = pid;

  const icon = document.createElement('span');
  icon.className = 'oauth-subscription-icon';
  icon.setAttribute('aria-hidden', 'true');
  icon.innerHTML = brandIconHtml(card.dataset.subscriptionBrand, 24);

  const head = document.createElement('span');
  head.className = 'oauth-subscription-head';
  const title = document.createElement('span');
  title.className = 'oauth-subscription-name';
  title.id = `${card.id}-tile-name`;
  const priceChip = document.createElement('span');
  priceChip.className = 'oauth-subscription-price';
  const hint = subscriptionPriceHint(pid);
  priceChip.textContent = hint;
  priceChip.hidden = !hint;
  head.append(title, priceChip);

  const caption = document.createElement('span');
  caption.className = 'oauth-subscription-caption';
  const captionText = subscriptionTileCaption(pid);
  caption.textContent = captionText;
  caption.hidden = !captionText;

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
  meta.append(badge, method, creditChip, cliChip);

  button.setAttribute('aria-labelledby', title.id);
  button.setAttribute('aria-describedby', badge.id);
  const arrow = document.createElement('span');
  arrow.className = 'oauth-subscription-arrow';
  arrow.setAttribute('aria-hidden', 'true');
  button.replaceChildren(icon, head, caption, meta, arrow);

  const sync = () => {
    const fallback = name.textContent?.trim() ?? '';
    title.textContent = subscriptionDisplayName(pid, fallback);
    badge.className = status.className;
    badge.textContent = status.textContent;
    const credit = pid ? getSubscriptionDirectoryEntry(pid)?.api_credit : undefined;
    const hasCredit = Boolean(credit?.connected);
    if (hasCredit) {
      creditChip.textContent = t('settings.subscriptionApiCreditTileChip');
      creditChip.hidden = false;
    } else {
      creditChip.textContent = '';
      creditChip.hidden = true;
    }
    const hasCli = Boolean(pid && hasActiveLocalCli(pid));
    if (hasCli) {
      cliChip.textContent = t('settings.subscriptionCliTileChip');
      cliChip.hidden = false;
    } else {
      cliChip.textContent = '';
      cliChip.hidden = true;
    }
    const connected = status.classList.contains('authenticated') || hasCredit || hasCli;
    button.classList.toggle('is-connected', connected);

    const staticGuide = guideHostForStaticCard(card);
    if (staticGuide && pid) {
      const entry = getSubscriptionDirectoryEntry(pid);
      renderSubscriptionGuide(staticGuide, {
        provider: pid,
        connected: status.classList.contains('authenticated'),
        consoleUrl: entry?.key_console_url,
        docsUrl: entry?.terms_url,
      });
    }
    onStateChange();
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
      observer.observe(node, {
        attributes: true, attributeFilter: ['class'], childList: true,
        characterData: true, subtree: true,
      });
    },
    disconnect: () => observer.disconnect(),
  };
}

function hydrateProviderActions(detail: HTMLElement): void {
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
  let activeFilter: DirectoryFilter = 'all';
  const staticBadges = createMirrors();
  const planBadges = createMirrors();
  const scroller = overview.closest<HTMLElement>('.settings-content');
  let overviewScroll = 0;

  const filterBar = byId('oauthDirectoryFilters');
  const signInSection = byId('oauthSignInSection');
  const planSection = byId('oauthPlanSection');
  const signInCount = byId('oauthSignInCount');
  const planCount = byId('oauthPlanCount');
  const filterEmpty = byId('oauthFilterEmpty');

  function sortConnectedFirst(container: HTMLElement) {
    const tiles = [...container.querySelectorAll<HTMLButtonElement>(':scope > .oauth-subscription-tile')];
    if (tiles.length < 2) return;
    tiles.forEach((btn, idx) => {
      if (!btn.dataset.subOrder) btn.dataset.subOrder = String(idx);
    });
    const sorted = [...tiles].sort((a, b) => {
      const diff = Number(isTileConnected(b)) - Number(isTileConnected(a));
      return diff !== 0 ? diff : Number(a.dataset.subOrder) - Number(b.dataset.subOrder);
    });
    const changed = sorted.some((btn, idx) => btn !== tiles[idx]);
    if (changed) container.append(...sorted);
  }

  function applyFilterAndCounts() {
    sortConnectedFirst(signInTiles);
    sortConnectedFirst(planTiles);
    const signInButtons = [...signInTiles.querySelectorAll<HTMLButtonElement>('.oauth-subscription-tile')];
    const planButtons = [...planTiles.querySelectorAll<HTMLButtonElement>('.oauth-subscription-tile')];

    let visibleSignIn = 0;
    let connectedSignIn = 0;
    for (const btn of signInButtons) {
      const conn = isTileConnected(btn);
      if (conn) connectedSignIn++;
      const show = activeFilter === 'all' || activeFilter === 'signin' || (activeFilter === 'connected' && conn);
      btn.hidden = !show;
      if (show) visibleSignIn++;
    }

    let visiblePlan = 0;
    let connectedPlan = 0;
    for (const btn of planButtons) {
      const conn = isTileConnected(btn);
      if (conn) connectedPlan++;
      const show = activeFilter === 'all' || activeFilter === 'plan' || (activeFilter === 'connected' && conn);
      btn.hidden = !show;
      if (show) visiblePlan++;
    }

    if (signInSection) signInSection.hidden = visibleSignIn === 0;
    if (planSection) planSection.hidden = visiblePlan === 0;
    if (filterEmpty) filterEmpty.hidden = visibleSignIn + visiblePlan > 0;

    if (signInCount) {
      signInCount.textContent = connectedSignIn > 0
        ? t('settings.subscriptionGroupCountConnected', {connected: connectedSignIn, total: signInButtons.length})
        : t('settings.subscriptionGroupCountTotal', {total: signInButtons.length});
    }
    if (planCount) {
      planCount.textContent = connectedPlan > 0
        ? t('settings.subscriptionGroupCountConnected', {connected: connectedPlan, total: planButtons.length})
        : t('settings.subscriptionGroupCountTotal', {total: planButtons.length});
    }

    if (filterBar) {
      const total = signInButtons.length + planButtons.length;
      const connected = connectedSignIn + connectedPlan;
      for (const pill of filterBar.querySelectorAll<HTMLButtonElement>('[data-sub-filter]')) {
        const mode = pill.dataset.subFilter as DirectoryFilter;
        const isActive = mode === activeFilter;
        pill.classList.toggle('is-active', isActive);
        pill.setAttribute('aria-selected', String(isActive));
        const baseKey = mode === 'connected' ? 'settings.subscriptionFilterConnected'
          : mode === 'signin' ? 'settings.subscriptionFilterSignIn'
          : mode === 'plan' ? 'settings.subscriptionFilterPlan'
          : 'settings.subscriptionFilterAll';
        const n = mode === 'connected' ? connected
          : mode === 'signin' ? signInButtons.length
          : mode === 'plan' ? planButtons.length
          : total;
        pill.textContent = `${t(baseKey)} (${n})`;
      }
    }
  }

  const onFilterClick = (event: Event) => {
    const target = (event.target as HTMLElement | null)?.closest<HTMLButtonElement>('[data-sub-filter]');
    if (!target) return;
    const mode = target.dataset.subFilter as DirectoryFilter;
    if (mode === 'all' || mode === 'connected' || mode === 'signin' || mode === 'plan') {
      activeFilter = mode;
      applyFilterAndCounts();
    }
  };
  filterBar?.addEventListener('click', onFilterClick);

  let claudeCliScope: LifecycleScope | null = null;
  let codexCliScope: LifecycleScope | null = null;
  let localClisHubScope: LifecycleScope | null = null;
  const hubHost = byId('oauthLocalClisHubSection');
  const hubSession = currentSettingsReadSession();
  if (hubHost && hubSession?.isCurrent()) {
    localClisHubScope = mountLocalClisHub(hubHost, hubSession);
  }

  function unmountStandaloneCredits() {
    const claudeCredit = byId('oauthClaudeCredit');
    if (claudeCredit) unmountSubscriptionApiCredit('claude', claudeCredit);
    const agyCredit = byId('oauthAntigravityCredit');
    if (agyCredit) unmountSubscriptionApiCredit('antigravity', agyCredit);
    claudeCliScope?.destroy();
    claudeCliScope = null;
    codexCliScope?.destroy();
    codexCliScope = null;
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
    const pid = providerIdForCard(card);
    const staticGuide = guideHostForStaticCard(card);
    if (staticGuide && pid) {
      const badgeEl = card.querySelector<HTMLElement>('.oauth-status-badge');
      const entry = getSubscriptionDirectoryEntry(pid);
      renderSubscriptionGuide(staticGuide, {
        provider: pid,
        connected: Boolean(badgeEl?.classList.contains('authenticated')),
        consoleUrl: entry?.key_console_url,
        docsUrl: entry?.terms_url,
      });
    }
    subscriptionUsage.showDetail(card);
    if (card.id === 'oauthDetailCodex') {
      setCodexAccountDetailActive(true);
      const codexCli = byId('oauthCodexCli');
      const session = currentSettingsReadSession();
      if (codexCli && session?.isCurrent()) {
        codexCliScope?.destroy();
        codexCliScope = mountExternalCliCard(codexCli, session, {
          subscription: 'codex',
          driver: 'codex_app_server',
          title: 'Codex (CLI)',
          brand: 'openai',
        });
      }
    }
    if (card.id === 'oauthDetailKimi') setKimiAccountDetailActive(true);
    if (card.id === 'oauthDetailClaude') {
      const claudeCredit = byId('oauthClaudeCredit');
      if (claudeCredit) mountSubscriptionApiCredit(claudeCredit, {provider: 'claude'});
      const claudeCli = byId('oauthClaudeCli');
      const session = currentSettingsReadSession();
      if (claudeCli && session?.isCurrent()) {
        claudeCliScope?.destroy();
        claudeCliScope = mountExternalCliCard(claudeCli, session, {
          subscription: 'claude',
          driver: 'claude_code',
          title: 'Claude Code (CLI)',
          brand: 'claude',
        });
      }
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
      const cliChip = tileButton.querySelector<HTMLElement>('.oauth-tile-cli-badge');
      if (!pid || !chip) continue;
      const credit = getSubscriptionDirectoryEntry(pid)?.api_credit;
      const hasCredit = Boolean(credit?.connected);
      if (hasCredit) {
        chip.textContent = t('settings.subscriptionApiCreditTileChip');
        chip.hidden = false;
      } else {
        chip.textContent = '';
        chip.hidden = true;
      }
      const hasCli = hasActiveLocalCli(pid);
      if (cliChip) {
        cliChip.textContent = hasCli ? t('settings.subscriptionCliTileChip') : '';
        cliChip.hidden = !hasCli;
      }
      const badge = tileButton.querySelector<HTMLElement>('.oauth-status-badge');
      const connected = Boolean(badge?.classList.contains('authenticated')) || hasCredit || hasCli;
      tileButton.classList.toggle('is-connected', connected);
    }
    applyFilterAndCounts();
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
  signInTiles.replaceChildren(...signInCards.map(card => tile(card, open, staticBadges, applyFilterAndCounts)));

  function syncPlans() {
    const cards = [
      ...staticPlanCards,
      ...planCards.querySelectorAll<HTMLElement>(':scope > [data-subscription-brand]'),
    ];
    const oldTile = document.activeElement;
    const focusedPlan = oldTile && planTiles.contains(oldTile) ? oldTile.getAttribute('aria-controls') : null;
    planBadges.disconnect();
    const buttons = cards.map(card => tile(card, open, planBadges, applyFilterAndCounts));
    // Float connected plans to the front so active subscriptions stay scannable.
    buttons.sort((a, b) => Number(isTileConnected(b)) - Number(isTileConnected(a)));
    planTiles.replaceChildren(...buttons);
    applyFilterAndCounts();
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
    localClisHubScope?.destroy();
    localClisHubScope = null;
    openByProvider = undefined;
    filterBar?.removeEventListener('click', onFilterClick);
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
