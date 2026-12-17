/** Only a wake-up crosses tabs. The authenticated status read owns the result. */
import { t } from '../../i18n';
import { createDialog } from '../../ui';
import { el } from './dom';
import type { DevicesClient } from './client';
import type { ColabInventory } from './colab';

export type ColabMode = 'builtin' | 'custom_byo';

function channel(flow: string): BroadcastChannel | undefined {
  try { return new BroadcastChannel('tofu.colab.' + flow); } catch { return undefined; }
}

export function completeColabPopup(flow: string, closed: () => void): () => void {
  const sender = channel(flow);
  sender?.postMessage('complete');
  sender?.close();
  const dialog = createDialog({
    title: 'Google Colab', body: el('p', 'rh-colab__lead', t('devicesPage.colab.returnToTofu')),
    actions: [{ id: 'close', label: t('common.close') }],
  });
  void dialog.open().then(closed);
  window.close();
  return () => dialog.close();
}

/** Poll the local status endpoint when OAuth redirects or opener isolation prevent delivery. */
export function waitForColab(client: DevicesClient, flow: string, signal: AbortSignal): Promise<ColabInventory> {
  return new Promise((resolve, reject) => {
    const listener = channel(flow);
    let timer: number | undefined;
    let checking = false;
    let done = false;
    function dispose() {
      done = true;
      window.clearTimeout(timer);
      window.removeEventListener('focus', check);
      signal.removeEventListener('abort', cancel);
      listener?.close();
    }
    function cancel() {
      dispose();
      reject(new DOMException('Cancelled', 'AbortError'));
    }
    async function check() {
      if (checking || done) return;
      window.clearTimeout(timer);
      checking = true;
      try {
        const status = await client.colabStatus!(signal);
        if (done) return;
        if (status.flow_id !== flow) {
          dispose();
          reject({ code: 'invalid_oauth_state' });
        } else if (!status.pending) {
          dispose();
          resolve(status);
        }
      } catch (error) {
        dispose();
        reject(error);
      } finally {
        checking = false;
        if (!done) timer = window.setTimeout(check, 2000);
      }
    }
    if (signal.aborted) { cancel(); return; }
    signal.addEventListener('abort', cancel, { once: true });
    window.addEventListener('focus', check);
    if (listener) listener.onmessage = () => void check();
    timer = window.setTimeout(check, 2000);
  });
}
