/** Add-device wizard: connect a machine with one one-shot pairing (link, command or code) → confirm the
 * device that redeemed it → name it and choose what this Home allows.
 *
 * Desktop apps, servers and containers share ONE pairing; the redeeming node declares its own kind, so the
 * wizard never asks the owner to classify the machine. Browser extensions, phones and other Homes are not
 * pairing devices: they are a direct install button and short notes beside the single real flow.
 * The code is minted by the Home (POST /api/v4/desktop/pair-code) and is single-use with a short expiry; a
 * node that redeems it waits as `pending` until the owner confirms here (owner decision 5), so a leaked code
 * cannot silently add a machine. The wizard notices the redeeming node through the live store (the registry
 * publishes `devices.changed`), never by polling. The preset only sets the Home ceiling; the device keeps its
 * own switch. Entry point: openAddDeviceWizard. Dependencies: the devices store, ui kit, i18n.
 */
import { errorMessage as errorText } from '../../api/errors';
import { copyTextToClipboard } from '../../core/clipboard';
import { t } from '../../i18n';
import { createAlert, createButton, createChoice, createDialog, createField, createSpinner, toast } from '../../ui';
import { clockTime, el } from './dom';
import { defaultKindLabel, routeLabel, tierLongLabel } from './labels';
import type { DevicesSnapshot, DevicesStore } from './live';
import { PRESETS, TIERS, type DeviceRow, type PresetName } from './model';
import { ensureRelay } from './relay';
import type { PairCode } from './client';

type Step = 1 | 2 | 3 | 4;

export interface WizardPorts {
  /** Page base the pairing link is built on (origin + proxy prefix). */
  pageBase(): string;
  openBrowserExtension(): void;
  openDesktopDownloads?(): void;
  openMobile?(): void;
  /** Optional seam for testing custom protocol (`tofu://pair?link=...`) launches. */
  openDesktopUri?(uri: string): void;
  now?(): number;
}

function buildDesktopPairUri(link: string): string {
  return `tofu://pair?link=${encodeURIComponent(link)}`;
}

function triggerProtocolUri(uri: string): void {
  const anchor = document.createElement('a');
  anchor.href = uri;
  anchor.style.display = 'none';
  document.body.append(anchor);
  anchor.click();
  anchor.remove();
}

function copyButton(value: string): HTMLButtonElement {
  const button = createButton({ label: t('devicesPage.wizard.copy'), variant: 'secondary', size: 'sm',
    onClick: async () => {
      if (await copyTextToClipboard(value)) {
        button.textContent = t('devicesPage.wizard.copied');
      } else {
        toast(t('devicesPage.error.copy', { message: errorText('clipboard unavailable') }), { variant: 'error' });
      }
    } });
  return button;
}

function codeBlock(value: string, className = ''): HTMLElement {
  const wrap = el('div', `devices-wizard__code ui-row ${className}`);
  const code = el('code', '', value);
  wrap.append(code, copyButton(value));
  return wrap;
}

function headlessCommand(code: PairCode): string {
  return code.command || `tofu node --join '${code.link}'`;
}

export function openAddDeviceWizard(store: DevicesStore, ports: WizardPorts, confirmNodeId?: string,
  onClosed?: () => void): () => void {
  const now = ports.now || (() => Date.now());
  const body = el('div', 'devices-wizard');
  const dialog = createDialog({ title: t('devicesPage.wizard.title'), body });
  dialog.el.classList.add('devices-wizard-shell');
  let step: Step = confirmNodeId ? 3 : 1;
  let code: PairCode | null = null;
  let minting = false;
  let mintError = '';
  let expired = false;
  let desktopLaunched = false;
  let expiryTimer: ReturnType<typeof setTimeout> | null = null;
  let knownKeys = new Set<string>();
  let nodeId = confirmNodeId || '';
  let confirmedWithoutReview = false;
  let busy = false;
  let preset: PresetName | null = 'full';
  let presetError: string | null = null;
  let makeDefault = false;
  let name = '';

  const rowOf = (snapshot: DevicesSnapshot): DeviceRow | null =>
    snapshot.fleet?.rows.find(row => row.nodeId === nodeId) || null;

  const mint = async () => {
    minting = true; mintError = ''; expired = false; desktopLaunched = false; code = null;
    knownKeys = new Set((store.snapshot().fleet?.rows || []).map(row => row.key));
    render();
    try {
      code = await store.client.pairCode(ports.pageBase());
      if (expiryTimer) clearTimeout(expiryTimer);
      expiryTimer = setTimeout(() => { expired = true; render(); }, Math.max(0, code.expires_at * 1000 - now()));
    } catch (error) {
      mintError = errorText(error);
    } finally {
      minting = false;
      render();
    }
  };

  const stepper = () => {
    const list = el('ol', 'devices-wizard__steps');
    const labels = [t('devicesPage.wizard.step1'), t('devicesPage.wizard.step2'), t('devicesPage.wizard.step3'),
      t('devicesPage.wizard.step4')];
    labels.forEach((label, index) => {
      const item = el('li', 'devices-wizard__step');
      const number = el('span', 'devices-wizard__step-number', String(index + 1));
      number.setAttribute('aria-hidden', 'true');
      item.append(number, el('span', '', label));
      if (index + 1 === step) item.setAttribute('aria-current', 'step');
      if (index + 1 < step) item.classList.add('devices-wizard__step--done');
      list.append(item);
    });
    return list;
  };

  const footer = (...buttons: HTMLElement[]) => {
    const bar = el('div', 'devices-wizard__footer ui-row ui-row--wrap');
    bar.append(...buttons);
    return bar;
  };

  const note = (title: string, body: string, detail: string, action?: HTMLElement, extra?: HTMLElement) => {
    const row = el('div', 'devices-wizard__note');
    row.append(el('h4', '', title), el('p', 'devices-muted', body), el('p', 'devices-muted', detail));
    if (extra) row.append(extra);
    if (action) row.append(action);
    return row;
  };

  const chooseAction = () => {
    const panel = el('div', 'devices-wizard__panel');
    panel.append(el('h3', '', t('devicesPage.wizard.step1')));
    const machine = el('div', 'devices-wizard__kind devices-wizard__kind--selected');
    machine.append(el('h4', '', t('devicesPage.wizard.machineTitle')),
      el('p', 'devices-muted', t('devicesPage.wizard.machineBody')),
      el('p', 'devices-muted', `${t('devicesPage.wizard.kindComputerBody')} ${t('devicesPage.wizard.kindServerBody')}`));
    if (ports.openDesktopDownloads) machine.append(createButton({
      label: t('devicesPage.wizard.downloadDesktop'), variant: 'secondary', size: 'sm', wrap: true,
      onClick: () => { dialog.close(); ports.openDesktopDownloads?.(); },
    }));
    panel.append(machine);

    const notes = el('div', 'devices-wizard__notes');
    notes.append(el('h4', '', t('devicesPage.wizard.notesTitle')));
    notes.append(note(t('devicesPage.wizard.kindBrowser'), t('devicesPage.wizard.kindBrowserBody'),
      t('devicesPage.wizard.browserBody'),
      createButton({ label: t('devicesPage.wizard.browserOpen'), variant: 'secondary', size: 'sm',
        onClick: () => { dialog.close(); ports.openBrowserExtension(); } })));
    notes.append(note(t('devicesPage.wizard.kindPhone'), t('devicesPage.wizard.kindPhoneBody'),
      t('devicesPage.wizard.phoneBody'), ports.openMobile ? createButton({
        label: t('devicesPage.hub.mobileConnectBtn'), variant: 'secondary', size: 'sm', wrap: true,
        onClick: () => { dialog.close(); ports.openMobile?.(); },
      }) : undefined, codeBlock(ports.pageBase() || window.location.origin)));
    notes.append(note(t('devicesPage.wizard.kindHome'), t('devicesPage.wizard.kindHomeBody'),
      t('devicesPage.wizard.homeBody')));
    panel.append(notes, footer(
      createButton({ label: t('devicesPage.cancel'), variant: 'ghost', onClick: () => dialog.close() }),
      createButton({ label: t('devicesPage.wizard.next'), variant: 'primary', onClick: () => {
        step = 2;
        void mint();
      } }),
    ));
    return panel;
  };

  const connect = () => {
    const panel = el('div', 'devices-wizard__panel');
    panel.append(el('h3', '', t('devicesPage.wizard.step2')));
    const back = createButton({ label: t('devicesPage.wizard.back'), variant: 'ghost', onClick: () => { step = 1; render(); } });
    if (minting || (!code && !mintError)) {
      const loading = el('div', 'ui-row');
      loading.append(createSpinner({ size: 'sm', label: t('devicesPage.wizard.minting') }), el('span', '', t('devicesPage.wizard.minting')));
      panel.append(loading, footer(back));
      return panel;
    }
    if (mintError || !code) {
      panel.append(el('p', 'devices-error', t('devicesPage.wizard.pairFailed', { message: mintError })),
        footer(back, createButton({ label: t('devicesPage.retry'), variant: 'primary', onClick: () => void mint() })));
      return panel;
    }
    const expiry = el('p', expired ? 'devices-error' : 'devices-muted', expired
      ? t('devicesPage.wizard.expired') : t('devicesPage.wizard.expires', { time: clockTime(code.expires_at * 1000) }));
    panel.append(expiry);
    if (!expired) {
      const desktopRow = el('div', 'ui-row ui-row--wrap');
      const launchDesktop = createButton({
        label: t('devicesPage.wizard.openDesktopApp'),
        variant: 'primary',
        wrap: true,
        onClick: () => {
          ensureRelay();
          const uri = buildDesktopPairUri(code!.link);
          desktopLaunched = true;
          render();
          if (ports.openDesktopUri) ports.openDesktopUri(uri);
          else triggerProtocolUri(uri);
        },
      });
      desktopRow.append(launchDesktop);
      panel.append(el('h4', '', t('devicesPage.wizard.kindComputer')), desktopRow);
      if (desktopLaunched) {
        panel.append(el('p', 'devices-muted', t('devicesPage.wizard.desktopLaunched')));
      }
      panel.append(el('p', '', t('devicesPage.wizard.computerBody')), codeBlock(code.link));
      panel.append(el('h4', '', t('devicesPage.wizard.kindServer')),
        el('p', '', t('devicesPage.wizard.step2Server')), codeBlock(headlessCommand(code), 'devices-wizard__command'));
      panel.append(el('p', 'devices-muted', t('devicesPage.wizard.orCode')));
      const digits = el('div', 'devices-wizard__digits', `${code.code.slice(0, 3)} ${code.code.slice(3)}`);
      digits.setAttribute('aria-label', t('devicesPage.wizard.codeLabel', { code: code.code.split('').join(' ') }));
      panel.append(digits, el('p', 'devices-muted', t('devicesPage.wizard.reach')));
      const next = el('ol', 'devices-wizard__next');
      next.setAttribute('aria-label', t('devicesPage.wizard.nextLabel'));
      next.append(el('li', '', t('devicesPage.wizard.nextConfirm')), el('li', '', t('devicesPage.wizard.nextAllow')));
      panel.append(next);
      const waiting = el('div', 'ui-row devices-wizard__waiting');
      waiting.setAttribute('role', 'status');
      waiting.append(createSpinner({ size: 'sm', label: t('devicesPage.wizard.waiting') }), el('span', '', t('devicesPage.wizard.waiting')));
      panel.append(waiting);
    }
    const actions = [back];
    if (!expired) actions.push(createButton({
      label: t('devicesPage.colab.refresh'), variant: 'secondary', onClick: () => void store.refresh(),
    }));
    if (expired) actions.push(createButton({ label: t('devicesPage.wizard.newCode'), variant: 'primary', onClick: () => void mint() }));
    panel.append(footer(...actions));
    return panel;
  };

  const review = (snapshot: DevicesSnapshot) => {
    const panel = el('div', 'devices-wizard__panel');
    panel.append(el('h3', '', t('devicesPage.wizard.step3')));
    const row = rowOf(snapshot);
    if (!row) {
      panel.append(el('p', 'devices-muted', snapshot.fleet ? t('devicesPage.wizard.gone') : t('devicesPage.loading')),
        footer(createButton({ label: t('devicesPage.cancel'), variant: 'ghost', onClick: () => dialog.close() })));
      return panel;
    }
    const card = el('div', 'ui-card devices-wizard__candidate');
    card.append(el('p', 'devices-wizard__candidate-title', t('devicesPage.wizard.wantsToJoin', { name: row.name })));
    const facts = [row.system, row.version ? `v${row.version}` : '',
      row.route ? t('devicesPage.wizard.reachedVia', { route: routeLabel(row.route) }) : '']
      .filter(Boolean);
    if (facts.length) card.append(el('p', 'devices-muted', facts.join(' · ')));
    if (row.fingerprint) {
      const fingerprint = el('p', '');
      fingerprint.append(t('devicesPage.wizard.fingerprint'), ' ', el('code', 'devices-wizard__fingerprint', row.fingerprint));
      card.append(fingerprint, el('p', 'devices-muted', t('devicesPage.wizard.fingerprintHint')));
    }
    panel.append(card, el('p', 'devices-muted', t('devicesPage.wizard.confirmHint')));
    const confirmFull = createButton({ label: t('devicesPage.wizard.confirmFull'), variant: 'primary', disabled: busy,
      onClick: async () => {
        if (!row.nodeId) return;
        const id = row.nodeId;
        busy = true; render();
        try {
          await store.client.confirm(id, row.name);
          name = row.name;
          await store.refresh();
          const fresh = store.snapshot();
          const freshRow = fresh.fleet?.rows.find(candidate => candidate.nodeId === id) || null;
          const permSource = fresh.sources?.permissions;
          const perms = freshRow?.permissions;
          const canApply = permSource?.state === 'ok' && !!perms && perms.node_id === id
            && Number.isSafeInteger(perms.rev) && perms.rev >= 0 && perms.rev === permSource.value.rev
            && !fresh.staleSources.includes('permissions');
          if (canApply && typeof store.setCeiling === 'function') {
            const full = PRESETS.full;
            const intent = Object.fromEntries(TIERS.filter(tier => tier !== 'read').map(tier => [tier, full[tier]]));
            await store.setCeiling(id, intent, perms.rev, fresh.ceilingReviews.get(id));
            toast(t('devicesPage.wizard.added', { name: row.name }), { variant: 'success' });
            dialog.close();
            return;
          }
          step = 4;
        } catch (error) {
          toast(t('devicesPage.error.save', { message: errorText(error) }), { variant: 'error' });
        } finally {
          await store.refresh();
          busy = false;
          render();
        }
      } });
    const confirm = createButton({ label: t('devicesPage.wizard.confirm'), variant: 'secondary', disabled: busy,
      onClick: async () => {
        busy = true; render();
        try {
          await store.client.confirm(row.nodeId || '', row.name);
          name = row.name;
          step = 4;
        } catch (error) {
          toast(t('devicesPage.error.save', { message: errorText(error) }), { variant: 'error' });
        } finally {
          await store.refresh();
          busy = false;
          render();
        }
      } });
    const reject = createButton({ label: t('devicesPage.wizard.reject'), variant: 'ghost', disabled: busy,
      onClick: async () => {
        busy = true; render();
        try {
          await store.client.reject(row.nodeId || '');
          toast(t('devicesPage.wizard.rejected'), { variant: 'info' });
          dialog.close();
        } catch (error) {
          toast(t('devicesPage.error.save', { message: errorText(error) }), { variant: 'error' });
        } finally {
          busy = false;
          await store.refresh();
        }
      } });
    panel.append(footer(reject, confirm, confirmFull));
    return panel;
  };

  const allow = (snapshot: DevicesSnapshot) => {
    const panel = el('div', 'devices-wizard__panel');
    panel.append(el('h3', '', t('devicesPage.wizard.step4')));
    const row = rowOf(snapshot);
    if (confirmedWithoutReview && row) {
      panel.append(el('p', '', t('devicesPage.wizard.joined', { name: row.name })));
    }
    const field = createField({ label: t('devicesPage.wizard.name'), value: name || row?.name || '' });
    const input = field.control as HTMLInputElement;
    input.addEventListener('input', () => { name = input.value; });
    panel.append(field.el);
    const source = snapshot.sources?.permissions;
    const permissions = row?.permissions;
    const canSetCeiling = source?.state === 'ok' && !!permissions && permissions.node_id === row?.nodeId
      && Number.isSafeInteger(permissions.rev) && permissions.rev >= 0 && permissions.rev === source.value.rev
      && !snapshot.staleSources.includes('permissions');
    const ceilingReview = row?.nodeId ? snapshot.ceilingReviews.get(row.nodeId) : undefined;
    if (presetError) {
      panel.append(createAlert({ variant: 'error', title: t('devicesPage.error.save', { message: presetError }) }).el);
      if (canSetCeiling) {
        const allowed = TIERS.filter(tier => permissions.home[tier]).map(tierLongLabel).join(' · ');
        panel.append(el('p', 'devices-muted', `${t('devicesPage.wizard.preset')}: ${allowed}`));
      }
    }
    if (!canSetCeiling) {
      const unsupported = source?.state === 'absent';
      panel.append(createAlert({ variant: 'warning', title: t(unsupported
        ? 'devicesPage.wizard.permissionsUnsupported' : 'devicesPage.wizard.permissionsUnreadable') }).el);
      if (!unsupported) {
        panel.append(createButton({ label: t('devicesPage.retry'), variant: 'secondary', size: 'sm', disabled: busy,
          onClick: async () => {
            busy = true; render();
            try { await store.refresh(); } finally { busy = false; render(); }
          } }));
      }
    }
    if (source?.state === 'ok') {
      const group = el('fieldset', 'devices-wizard__presets');
      group.append(el('legend', '', t('devicesPage.wizard.preset')));
      const presets: Array<[PresetName, string]> = [
        ['full', t('devicesPage.wizard.presetFull')],
        ['developer', t('devicesPage.wizard.presetDeveloper')],
        ['read', t('devicesPage.wizard.presetRead')],
      ];
      for (const [value, label] of presets) {
        group.append(createChoice({ type: 'radio', name: 'devicesWizardPreset', value, label, checked: preset === value,
          disabled: busy || !canSetCeiling || !!ceilingReview?.reading,
          onChange: checked => {
            if (!checked) return;
            preset = value;
            render();
          } }).el);
      }
      group.append(el('p', 'devices-muted', t('devicesPage.wizard.presetHint')));
      panel.append(group);
    }
    const defaultKind = row?.kind === 'server' ? 'server' : 'computer';
    if (snapshot.sources?.defaults.state === 'ok') {
      panel.append(createChoice({ type: 'checkbox', checked: makeDefault,
        label: t('devicesPage.wizard.makeDefault', { kind: defaultKindLabel(defaultKind) }),
        onChange: checked => { makeDefault = checked; } }).el);
    }
    const done = createButton({ label: t('devicesPage.wizard.done'), variant: 'primary',
      disabled: busy || !canSetCeiling || !!ceilingReview?.reading || (!!presetError && !preset),
      onClick: async () => {
        if (busy || !row?.nodeId || !canSetCeiling || ceilingReview?.reading || (presetError && !preset)) return;
        const id = row.nodeId;
        busy = true; render();
        try {
          const trimmed = name.trim();
          if (preset) {
            try {
              const selected = PRESETS[preset];
              // Done submits the entire editable preset, including reductions. A queued
              // predecessor may change tiers that already matched at render time.
              const intent = Object.fromEntries(TIERS.filter(tier => tier !== 'read').map(tier => [tier, selected[tier]]));
              await store.setCeiling(id, intent, permissions.rev, ceilingReview);
              preset = null;
              presetError = null;
            } catch (error) {
              preset = null;
              presetError = errorText(error);
              throw error;
            }
          }
          if (trimmed && trimmed !== row.name) await store.client.rename(id, trimmed);
          if (makeDefault) await store.client.setDefault(defaultKind, id);
          toast(t('devicesPage.wizard.added', { name: trimmed || row.name }), { variant: 'success' });
          dialog.close();
        } catch (error) {
          toast(t('devicesPage.error.save', { message: errorText(error) }), { variant: 'error' });
        } finally {
          busy = false;
          await store.refresh();
        }
      } });
    panel.append(footer(done));
    return panel;
  };

  const observe = (snapshot: DevicesSnapshot) => {
    if (step !== 2 || !code || !snapshot.fleet) return;
    const joined = snapshot.fleet.rows.find(row => !knownKeys.has(row.key) && row.nodeId
      && (row.kind === 'computer' || row.kind === 'server'));
    if (!joined?.nodeId) return;
    nodeId = joined.nodeId;
    if (joined.state === 'pending') {
      step = 3;
    } else {
      // A Home that admits nodes without a confirmation step: the node has already joined.
      confirmedWithoutReview = true;
      name = joined.name;
      step = 4;
    }
  };

  function render(snapshot: DevicesSnapshot = store.snapshot()) {
    observe(snapshot);
    const focused = document.activeElement instanceof HTMLInputElement && body.contains(document.activeElement)
      ? document.activeElement.name || document.activeElement.id : '';
    const panel = step === 1 ? chooseAction() : step === 2 ? connect() : step === 3 ? review(snapshot) : allow(snapshot);
    body.replaceChildren(stepper(), panel);
    if (focused) body.querySelector<HTMLInputElement>(`input[name="${CSS.escape(focused)}"]:checked, #${CSS.escape(focused)}`)?.focus();
  }

  const unsubscribe = store.subscribe(snapshot => render(snapshot));
  const onLanguage = () => render();
  window.addEventListener('tofu:language-change', onLanguage);
  void dialog.open().then(() => {
    unsubscribe();
    if (expiryTimer) clearTimeout(expiryTimer);
    window.removeEventListener('tofu:language-change', onLanguage);
    onClosed?.();
  });
  return () => dialog.close();
}
