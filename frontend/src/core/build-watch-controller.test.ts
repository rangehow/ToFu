// @vitest-environment jsdom
import { afterEach, expect, it, vi } from 'vitest';
import { dismissAllToasts, toast, type ToastHandle } from '../ui';
import { createBuildWatchController } from './build-watch-controller';

afterEach(dismissAllToasts);

it('repeated build pongs preserve the open page and only reload on the notice action', () => {
  document.body.innerHTML = '<textarea>unsent draft</textarea>';
  const reload = vi.fn();
  const unsubscribe = vi.fn();
  let pong!: (buildId: string) => void;
  let notice: ToastHandle | undefined;
  const watcher = createBuildWatchController({
    loadedBuildId: () => 'main-loaded.js',
    subscribeBuildId: listener => { pong = listener; return unsubscribe; },
    showUpdateNotice: buildId => {
      notice?.dismiss();
      if (buildId) notice = toast('New version available', {
        duration: 0, action: { label: 'Reload', onClick: reload },
      });
    },
  });
  watcher.start();
  pong('main-loaded.js');
  pong('invalid');
  expect(notice).toBeUndefined();
  pong('main-next.js');
  const firstNotice = notice!.el;
  pong('main-next.js');
  expect(notice!.el).toBe(firstNotice);
  expect(reload).not.toHaveBeenCalled();
  expect(document.querySelector('textarea')!.value).toBe('unsent draft');

  pong('main-loaded.js');
  expect(firstNotice.isConnected).toBe(false);
  pong('main-next.js');
  notice!.el.querySelector<HTMLButtonElement>('.ui-toast__action')!.click();
  expect(reload).toHaveBeenCalledTimes(1);
  watcher.destroy();
  pong('main-late.js');
  expect(unsubscribe).toHaveBeenCalledTimes(1);
  expect(document.querySelector('.ui-toast')).toBeNull();
});
