import '../styles/application/03-paper-reader.css';
import '../styles/application/03-paper-reader-streaming.css';
import '../styles/application/03-paper-reader-responsive.css';
import '../styles/application/03-paper-workbench.css';
import '../styles/application/03-paper-evidence.css';
import '../styles/application/03-paper-studio.css';
import '../styles/application/04-paper-reader-themes.css';
import '../styles/application/05-paper-report-studio.css';
import { ensureTemplateMounted } from '../application-shell/template-mount';
import { invokeFeatureEntry, type FeatureCallable } from '../runtime-bridge';
import { getRuntimeService } from '../runtime/app-runtime.js';
import { attachLazyEndpoints } from '../api/endpoint-registry/attach';
import { createPaperEndpoints } from '../api/endpoint-registry/paper';
import { createResearchEndpoints } from '../api/endpoint-registry/research';
import { featureRegistry } from '../feature-registry';
import '../runtime/paper-reader-presenters.generated.js';
import '../runtime/paper-media-presenters.generated.js';

const paperApiRoot = getRuntimeService('Api');
attachLazyEndpoints(paperApiRoot, 'paper', createPaperEndpoints);
attachLazyEndpoints(paperApiRoot, 'research', createResearchEndpoints);

// The retained Paper renderer still owns a small set of presentation seams.
// Install only that explicit surface before native owners evaluate: several
// owners wire lifecycle hooks at module load and must see these functions then.
const compatibilityTarget = featureRegistry as Window & Record<string, unknown>;
for (const name of [
  '_applyReportEventRaw',
  '_applyResolvedTitle',
  '_ensurePaperText',
  '_handlePaperKeyDown',
  '_loadOrGenerateReport',
  '_paintReportFromState',
  '_persistGeneratedReviewVenue',
  '_populatePaperReportModelDropdown',
  '_populateReviewVenueDropdown',
  '_renderFinalReport',
  '_renderReportSkeleton',
  '_reportView',
  '_resolveReviewVenue',
  '_restoreRebuttalPanel',
  '_showPaperLanding',
  '_syncReviewSegState',
  '_syncReportToolbar',
  '_teardownReadingTracker',
  '_updatePaperTitles',
] as const) {
  const service = getRuntimeService(name);
  if (typeof service === 'function' && typeof compatibilityTarget[name] !== 'function') {
    compatibilityTarget[name] = service;
  }
}

// Materialize the inert Paper workspace template after `withI18n(..., 'paper')`
// has loaded its locale pack and before native panel owners query its DOM.
ensureTemplateMounted('paperModeContainer');

// The manifest-owned media presenter imports its model UI and task owners
// statically, so those ports are ready before the remaining Paper domains.
const nativeReady = import('./paper/panel-owners');

export async function invoke(name: string, args: readonly unknown[], stub: FeatureCallable): Promise<unknown> {
  await nativeReady;
  return invokeFeatureEntry('paper', name, args, stub);
}
