// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import { createDesktopControl, type DesktopChat } from './desktop-control';

function fixture(chat: DesktopChat | null = { id: 'a' }) {
  document.body.innerHTML = '<div id="desktopToggle"></div><div id="mobileDesktop"></div><div id="desktopControlNotice"></div>';
  let current = chat;
  let generation = 0;
  const ports = {
    document, t: (key: string) => key,
    current: () => current,
    checkpoint: () => { const own = generation; return () => own === generation; },
    eligible: () => true,
    confirm: vi.fn(async () => true),
    create: vi.fn(async () => ({ conv_id: 'new', dispatched: false })),
    adopt: vi.fn((id: string): DesktopChat => current = { id }),
    patch: vi.fn(async (_id: string, _settings: { desktopEnabled?: boolean; desktopControlEnabled: boolean }) => ({ ok: true })),
    warn: vi.fn(), changed: vi.fn(),
  };
  const control = createDesktopControl(ports);
  control.paint();
  return { ports, control,
    navigate(next: DesktopChat | null) { generation++; current = next; control.paint(); },
    row: document.getElementById('desktopToggle')!,
    mobile: document.getElementById('mobileDesktop')!,
    notice: document.getElementById('desktopControlNotice')!,
  };
}

describe('paired desktop control', () => {
  it('requires consent and a durable grant before first send, then offers immediate revocation', async () => {
    const { ports, control, row, mobile, notice } = fixture(null);
    expect(row.getAttribute('aria-pressed')).toBe('false');
    expect(notice.hidden).toBe(true);
    ports.confirm.mockResolvedValueOnce(false);
    await control.toggle();
    expect(ports.create).not.toHaveBeenCalled();
    let release!: (r: { ok: boolean }) => void;
    ports.patch.mockImplementationOnce(() => new Promise(resolve => { release = resolve; }));
    const saving = control.toggle();
    await vi.waitFor(() => expect(ports.patch).toHaveBeenCalledWith('new', { desktopEnabled: true, desktopControlEnabled: true }));
    expect(control.blocksSend('new')).toBe(true);
    expect(ports.current()?.desktopEnabled).not.toBe(true);
    await control.toggle();
    expect(ports.patch).toHaveBeenCalledTimes(1);
    release({ ok: true });
    await saving;
    expect(control.blocksSend('new')).toBe(false);
    expect(ports.current()?.desktopEnabled).toBe(true);
    expect(mobile.getAttribute('aria-pressed')).toBe('true');
    expect(row.classList.contains('active')).toBe(true);
    expect(notice.hidden).toBe(false);
    ports.eligible = () => false;
    notice.querySelector('button')!.click();
    expect(ports.patch).toHaveBeenLastCalledWith('new', { desktopControlEnabled: false });
    await vi.waitFor(() => expect(notice.hidden).toBe(true));
    expect(ports.current()?.desktopEnabled).toBe(true);
    expect(ports.current()?.desktopControlEnabled).toBe(false);
    expect(ports.confirm).toHaveBeenCalledTimes(2);
  });

  it('never treats a legacy device wait or an incomplete grant as permission to control a computer', async () => {
    const { ports, control, navigate, notice } = fixture({ id: 'old', desktopEnabled: true });
    expect(notice.hidden).toBe(true);
    navigate({ id: 'other', desktopControlEnabled: true });
    expect(notice.hidden).toBe(true);
    ports.confirm.mockResolvedValue(false);
    await control.toggle();
    expect(ports.confirm).toHaveBeenCalledOnce();
    expect(ports.patch).not.toHaveBeenCalled();
  });

  it('drops a stale confirmation even if the next draft also has no ID', async () => {
    const { ports, control, navigate } = fixture(null);
    ports.confirm.mockImplementationOnce(async () => { navigate(null); return true; });
    await control.toggle();
    expect(ports.create).not.toHaveBeenCalled();
    expect(ports.patch).not.toHaveBeenCalled();
  });

  it('does not move consent across chats, local shells or workers', async () => {
    const first = { id: 'first', desktopEnabled: false };
    const { ports, control, navigate, notice } = fixture(first);
    ports.patch.mockImplementationOnce(async () => { navigate({ id: 'b' }); return { ok: true }; });
    await control.toggle();
    expect(first.desktopEnabled).toBe(true);
    expect(ports.current()?.desktopEnabled).toBeUndefined();
    expect(notice.hidden).toBe(true);
    for (const next of [{ id: 'worker-a' }, { id: 'coordinator-b' }, { id: 'draft', _localOnly: true }]) {
      navigate(next);
      await control.toggle();
    }
    expect(ports.patch).toHaveBeenCalledTimes(1);
  });

  it('keeps the revocation action visible after a rejection and releases the pending gate', async () => {
    const { ports, control, notice } = fixture({ id: 'a', desktopEnabled: true, desktopControlEnabled: true });
    ports.patch.mockRejectedValueOnce(new Error('lost response'));
    await control.toggle();
    expect(ports.warn).toHaveBeenCalled();
    expect(ports.current()?.desktopEnabled).toBe(true);
    expect(notice.hidden).toBe(false);
    expect(control.blocksSend('a')).toBe(true);
    await control.toggle();
    expect(notice.hidden).toBe(true);
  });
});
