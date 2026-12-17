/** Demand-loaded compaction snapshot drawer presentation entry. */
import '../styles/application/17-compaction-drawer.css';
import { featureRegistry } from '../feature-registry';
import { compactionPresentation } from './compaction-snapshot';
import '../runtime/compaction-viewer-presenters.generated.js';
import { invokeFeatureEntry, type FeatureCallable } from '../runtime-bridge';

featureRegistry.compactionPresentation = compactionPresentation;

export async function invoke(
  name: string,
  args: readonly unknown[],
  stub: FeatureCallable,
): Promise<unknown> {
  featureRegistry.compactionPresentation = compactionPresentation;
  return invokeFeatureEntry('compaction-viewer-presenters', name, args, stub);
}
