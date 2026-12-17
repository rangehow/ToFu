/** A browser installation offer can arrive before Settings loads. Keep the
 * browser's own install UI and consume the offer only on a user gesture. */
interface InstallOffer extends Event {
  prompt(): Promise<unknown>;
  userChoice?: Promise<unknown>;
}

let offer: InstallOffer | undefined;
export const webInstallChanges = new EventTarget();

export function clearWebInstallPrompt(): void {
  offer = undefined;
  webInstallChanges.dispatchEvent(new Event('change'));
}

export function captureWebInstallPrompt(event: Event): void {
  const next = event as InstallOffer;
  if (typeof next.prompt !== 'function') return;
  offer = next;
  const settled = () => { if (offer === next) clearWebInstallPrompt(); };
  void next.userChoice?.then(settled, settled);
  webInstallChanges.dispatchEvent(new Event('change'));
}

export function availableWebInstall(): (() => Promise<unknown>) | undefined {
  const next = offer;
  if (!next) return;
  return async () => {
    if (offer !== next) return;
    clearWebInstallPrompt();
    await next.prompt();
  };
}
