import { invokeFeatureEntry, type FeatureCallable } from '../runtime-bridge';
import { getRuntimeService, setRuntimeService } from '../runtime/app-runtime.js';
import { attachLazyEndpoints } from '../api/endpoint-registry/attach';
import { createChannelsEndpoints } from '../api/endpoint-registry/channels';
import { installOrchestrationApiClient, resolveOrchestrationApiClient } from './orchestration/api-client';
import './orchestration-core-owners';
import './orchestration-view-owners';
import './orchestration-studio-view-owners';
import '../runtime/orchestration-presenters.generated.js';

const orchestrationApiRoot = getRuntimeService('Api');
attachLazyEndpoints(orchestrationApiRoot, 'channels', createChannelsEndpoints);
installOrchestrationApiClient(orchestrationApiRoot as Parameters<typeof installOrchestrationApiClient>[0]);
setRuntimeService('resolveOrchestrationApiClient', resolveOrchestrationApiClient);

export async function invoke(
  name: string,
  args: readonly unknown[],
  stub: FeatureCallable,
): Promise<unknown> {
  return invokeFeatureEntry('orchestration', name, args, stub);
}
