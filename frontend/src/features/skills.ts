import { invokeFeatureEntry, type FeatureCallable } from '../runtime-bridge';
import { getRuntimeService } from '../runtime/app-runtime.js';
import { attachLazyEndpoints } from '../api/endpoint-registry/attach';
import { createSkillsEndpoints } from '../api/endpoint-registry/skills';
import './skills/panel';

attachLazyEndpoints(getRuntimeService('Api'), 'skills', createSkillsEndpoints);

/** Lazy Skills domain entry; behavior is installed by the panel owner. */
export async function invoke(
  name: string,
  args: readonly unknown[],
  stub: FeatureCallable,
): Promise<unknown> {
  return invokeFeatureEntry('skills', name, args, stub);
}
