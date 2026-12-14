import { invokeFeatureEntry, type FeatureCallable } from '../runtime-bridge';
import { getRuntimeService } from '../runtime/app-runtime.js';
import { attachLazyEndpoints } from '../api/endpoint-registry/attach';
import { createChannelsEndpoints } from '../api/endpoint-registry/channels';
import './orchestration-core-owners';
import './orchestration-view-owners';
import './orchestration-studio-view-owners';
import '../runtime/orchestration-presenters.generated.js';

attachLazyEndpoints(getRuntimeService('Api'), 'channels', createChannelsEndpoints);

export async function invoke(
  name: string,
  args: readonly unknown[],
  stub: FeatureCallable,
): Promise<unknown> {
  return invokeFeatureEntry('orchestration', name, args, stub);
}
