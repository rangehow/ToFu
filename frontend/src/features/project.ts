/** Demand-loaded Project workspace presentation entry. */
import '../styles/application/10-project-apply.css';
import '../runtime/project-presenters.generated.js';
import { invokeFeatureEntry, type FeatureCallable } from '../runtime-bridge';

export async function invoke(
  name: string,
  args: readonly unknown[],
  stub: FeatureCallable,
): Promise<unknown> {
  return invokeFeatureEntry('project', name, args, stub);
}
