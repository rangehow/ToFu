/** Consent belongs to one persisted chat. The composer only projects its setting.
 * A turn or a draft never grants desktop access by echoing toolbar defaults. */
import { createButton } from '../../ui/button';

export interface DesktopChat {
  id: string;
  _localOnly?: boolean;
  _coordinatorSource?: unknown;
  desktopEnabled?: boolean;
  desktopControlEnabled?: boolean;
}

interface Ports {
  document: Document;
  current(): DesktopChat | null;
  eligible(): boolean;
  checkpoint(): () => boolean;
  t(key: string): string;
  confirm(): Promise<boolean>;
  create(): Promise<{ conv_id?: string; dispatched?: boolean } | null>;
  adopt(id: string): DesktopChat;
  patch(id: string, patch: { desktopEnabled?: boolean; desktopControlEnabled: boolean }): Promise<{ ok: boolean } | null>;
  warn(): void;
  changed(): void;
}

export function createDesktopControl(ports: Ports) {
  const pending = new Set<string | null>();
  const uncertain = new Set<string>();
  const granted = (chat: DesktopChat | null) => chat?.desktopEnabled === true && chat.desktopControlEnabled === true;
  const allowed = (chat: DesktopChat | null) => !chat?._localOnly && !chat?._coordinatorSource
    && !/^(worker|coordinator)-/.test(chat?.id ?? '') && ports.eligible();

  function paint() {
    const chat = ports.current();
    const enabled = granted(chat);
    const unknown = Boolean(chat && uncertain.has(chat.id));
    const saving = pending.has(chat?.id ?? null);
    const disabled = saving || (!enabled && !unknown && !allowed(chat));
    for (const id of ['desktopToggle', 'mobileDesktop']) {
      const row = ports.document.getElementById(id);
      if (!row) continue;
      row.classList.toggle('active', enabled);
      row.classList.toggle('disabled', disabled);
      row.setAttribute('aria-pressed', unknown ? 'mixed' : String(enabled));
      row.setAttribute('aria-disabled', String(disabled));
      row.setAttribute('aria-busy', String(saving));
    }
    const notice = ports.document.getElementById('desktopControlNotice');
    if (!notice) return;
    notice.hidden = !enabled && !unknown;
    if (notice.hidden) return;
    let revoke = notice.querySelector('button');
    if (!revoke) {
      revoke = createButton({
        label: '', size: 'sm', wrap: true,
        onClick: () => { void toggle(true); },
      }, ports.document);
      notice.append(revoke);
    }
    revoke.disabled = saving;
    const label = ports.t(unknown ? 'toolbar.desktopUnknown' : 'toolbar.desktopActive');
    if (revoke.textContent !== label) revoke.textContent = label;
  }

  async function toggle(revokeOnly = false) {
    let chat = ports.current();
    const initial = chat?.id ?? null;
    if (pending.has(initial)) return;
    const enable = !revokeOnly && !granted(chat) && !(chat && uncertain.has(chat.id));
    if (enable ? !allowed(chat) : !chat) return;
    const current = ports.checkpoint();
    pending.add(initial);
    paint();
    try {
      if (enable) {
        if (!await ports.confirm() || !current() || ports.current() !== chat || !allowed(chat)) return;
        if (!chat) {
          // Settings PATCH requires an existing conversation. Never dispatch a
          // synthetic turn or carry a pending grant into a later draft.
          const receipt = await ports.create();
          if (!current() || ports.current() || !allowed(null)) return;
          if (!receipt?.conv_id || receipt.dispatched !== false) throw new Error('Invalid chat receipt');
          chat = ports.adopt(receipt.conv_id);
          pending.add(chat.id);
          paint();
        }
      }
      if (!chat) return;
      const update = enable
        ? { desktopEnabled: true, desktopControlEnabled: true }
        : { desktopControlEnabled: false };
      const response = await ports.patch(chat.id, update);
      if (!response?.ok) throw new Error('Unconfirmed desktop setting');
      uncertain.delete(chat.id);
      Object.assign(chat, update);
    } catch {
      // A dropped response can follow a committed grant. Keep a revoke-only
      // path available and never advertise an unconfirmed off state.
      if (chat) uncertain.add(chat.id);
      ports.warn();
    } finally {
      pending.delete(initial);
      if (chat) pending.delete(chat.id);
      paint();
      ports.changed();
    }
  }
  return { paint, toggle, granted, blocksSend: (id: string | null) => pending.has(id) || (id !== null && uncertain.has(id)) };
}
