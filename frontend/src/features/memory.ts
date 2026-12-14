import { invokeFeatureEntry, type FeatureCallable } from '../runtime-bridge';
import { getRuntimeService } from '../runtime/app-runtime.js';
import { attachLazyEndpoints } from '../api/endpoint-registry/attach';
import { createMemoryEndpoints } from '../api/endpoint-registry/memory';
import { createSkillsEndpoints } from '../api/endpoint-registry/skills';
import './memory/panel';
import './memory/preferences';

const memoryApiRoot = getRuntimeService('Api');
attachLazyEndpoints(memoryApiRoot, 'memory', createMemoryEndpoints);
attachLazyEndpoints(memoryApiRoot, 'skills', createSkillsEndpoints);

export async function invoke(name: string, args: readonly unknown[], stub: FeatureCallable): Promise<unknown> {
  return invokeFeatureEntry('memory', name, args, stub);
}
