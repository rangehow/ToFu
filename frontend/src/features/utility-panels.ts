/** Demand-loaded owner for update and timer utility panels. */
import '../styles/application/02-update-shell.css';
import '../styles/application/02-update-steps.css';
import '../styles/application/02-update-log.css';
import '../styles/application/08-timer-panels.css';
import '../styles/application/08-timer-panel-actions.css';
import '../runtime/utility-panels-runtime.generated.js';
import { getRuntimeService } from '../runtime/app-runtime.js';
import { attachLazyEndpoints } from '../api/endpoint-registry/attach';
import { createUpdateEndpoints } from '../api/endpoint-registry/update';
import {
  announceFeatureDomainLoaded,
  invokeFeatureEntry,
  type FeatureCallable,
} from '../runtime-bridge';

attachLazyEndpoints(getRuntimeService('Api'), 'update', createUpdateEndpoints);

export async function prepare(): Promise<void> {
  announceFeatureDomainLoaded('utility-panels');
}

export async function invoke(
  name: string,
  args: readonly unknown[],
  stub: FeatureCallable,
): Promise<unknown> {
  return invokeFeatureEntry('utility-panels', name, args, stub);
}
