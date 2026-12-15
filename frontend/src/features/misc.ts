import '../styles/application/10-file-change-modal.css';
import { setRuntimeService } from '../runtime/app-runtime.js';
import {
  closeApplyCodeDialog,
  ensureApplyCodeDialog,
  openApplyCodeDialog,
} from '../surfaces/apply-code-dialog';
import { invokeFeatureEntry, type FeatureCallable } from '../runtime-bridge';

setRuntimeService('_ensureApplyCodeDialog', ensureApplyCodeDialog);
setRuntimeService('_openApplyCodeDialog', openApplyCodeDialog);
setRuntimeService('_closeApplyCodeDialog', closeApplyCodeDialog);

export async function invoke(name: string, args: readonly unknown[], stub: FeatureCallable): Promise<unknown> {
  return invokeFeatureEntry('misc', name, args, stub);
}
