/** Demand-loaded per-round cost & cache-break popover entry. */
import '../styles/application/05-cost-popover.css';
import '../runtime/cost-popover-runtime.generated.js';
import { invokeFeatureEntry, type FeatureCallable } from '../runtime-bridge';

export async function invoke(
  name: string,
  args: readonly unknown[],
  stub: FeatureCallable,
): Promise<unknown> {
  return invokeFeatureEntry('cost-popover', name, args, stub);
}
