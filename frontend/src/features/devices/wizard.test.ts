// @vitest-environment jsdom
import { beforeAll, describe, expect, it, vi } from 'vitest';
import { t } from '../../i18n';
import type { DevicesSnapshot, DevicesStore } from './live';
import { openAddDeviceWizard } from './wizard';

beforeAll(() => {
  HTMLDialogElement.prototype.showModal = function () { this.open = true; };
  HTMLDialogElement.prototype.close = function () {
    this.open = false;
    this.dispatchEvent(new Event('close'));
  };
});

const snapshot = {
  fleet: null, sources: null, loading: true, disconnected: false, syncedAt: null,
  restartedAt: null, staleSources: [], ceilingReviews: new Map(),
} as DevicesSnapshot;

const pairing = {
  code: '123456',
  link: 'https://home/#tofu-pair=secret',
  command: "tofu node --join 'https://home/#tofu-pair=secret'",
  expires_at: Math.floor(Date.now() / 1000) + 300,
};

function setup() {
  document.body.innerHTML = '';
  const pairCode = vi.fn(async () => pairing);
  const subscribe = vi.fn((listener: (value: DevicesSnapshot) => void) => {
    listener(snapshot);
    return () => {};
  });
  const store = {
    snapshot: () => snapshot,
    subscribe,
    refresh: async () => {},
    client: { pairCode },
  } as unknown as DevicesStore;
  const ports = { pageBase: () => 'https://home/', openBrowserExtension: vi.fn(),
    openDesktopDownloads: vi.fn(), openMobile: vi.fn(), openDesktopUri: vi.fn() };
  return { store, ports, pairCode, close: openAddDeviceWizard(store, ports) };
}

const wizard = () => document.querySelector<HTMLElement>('.devices-wizard')!;

function button(label: string): HTMLButtonElement {
  const found = [...wizard().querySelectorAll<HTMLButtonElement>('button')]
    .find(candidate => candidate.textContent === label);
  if (!found) throw new Error(`missing button ${label}`);
  return found;
}

describe('add-device wizard', () => {
  it('opens downloads and mobile access without minting a computer pairing', () => {
    const desktop = setup();
    button(t('devicesPage.wizard.downloadDesktop')).click();
    expect(desktop.ports.openDesktopDownloads).toHaveBeenCalledOnce();
    expect(desktop.pairCode).not.toHaveBeenCalled();
    const mobile = setup();
    button(t('devicesPage.hub.mobileConnectBtn')).click();
    expect(mobile.ports.openMobile).toHaveBeenCalledOnce();
    expect(mobile.pairCode).not.toHaveBeenCalled();
  });

  it('offers one machine flow, not five device kinds, and installs the extension directly', () => {
    const { ports, pairCode, close } = setup();
    expect(wizard().querySelector('input[name="devicesWizardKind"]')).toBeNull();
    expect(wizard().querySelector('[role="radiogroup"]')).toBeNull();
    expect(wizard().textContent).toContain(t('devicesPage.wizard.machineTitle'));
    const notes = wizard().querySelector('.devices-wizard__notes')!;
    expect(notes.textContent).toContain(t('devicesPage.wizard.kindBrowser'));
    expect(notes.textContent).toContain(t('devicesPage.wizard.kindPhone'));
    expect(notes.textContent).toContain(t('devicesPage.wizard.kindHome'));
    expect(pairCode).not.toHaveBeenCalled();

    button(t('devicesPage.wizard.browserOpen')).click();
    expect(ports.openBrowserExtension).toHaveBeenCalledTimes(1);
    expect(pairCode).not.toHaveBeenCalled();
    close();
  });

  it('mints one kind-free pairing and shows both the desktop link and the headless command', async () => {
    const { store, ports, pairCode, close } = setup();
    const refresh = vi.spyOn(store, 'refresh');
    button(t('devicesPage.wizard.next')).click();
    await vi.waitFor(() => expect(pairCode).toHaveBeenCalledTimes(1));
    expect(pairCode).toHaveBeenCalledWith('https://home/');
    await vi.waitFor(() => expect(wizard().textContent).toContain(pairing.command));
    expect(wizard().textContent).toContain(t('devicesPage.wizard.kindComputer'));
    expect(wizard().textContent).toContain(t('devicesPage.wizard.kindServer'));
    expect(wizard().textContent).toContain(pairing.link);
    expect(wizard().textContent).toContain('123 456');
    button(t('devicesPage.wizard.openDesktopApp')).click();
    expect(ports.openDesktopUri).toHaveBeenCalledWith(
      `tofu://pair?link=${encodeURIComponent(pairing.link)}`,
    );
    expect(wizard().textContent).toContain(t('devicesPage.wizard.desktopLaunched'));
    button(t('devicesPage.colab.refresh')).click();
    expect(refresh).toHaveBeenCalledOnce();
    expect(pairCode).toHaveBeenCalledTimes(1);
    close();
  });
});
