/**
 * Unified declarative DDL Smart Submission Hub surface (`submission-hub`).
 *
 * Mounted in:
 * 1. `#/world` Owner Command Desk (`submissions` tab, `variant: 'embedded'`)
 * 2. Paper Mode DDL Hub dialog (`openSubmissionHubModal`, `variant: 'modal'`)
 */
import './surface.css';
import { ensureI18nDomains, isI18nDomainLoaded, t as i18nT } from '../../i18n';
import { toast } from '../../ui';
import { defineSurface, type SurfaceHandle } from '../runtime';
import {
  createSubmissionCampaign,
  deleteSubmissionCampaign,
  downloadAdhocBundleZip,
  downloadCampaignBundleZip,
  exportAdhocBundleDir,
  exportCampaignBundleDir,
  getSubmissionHubState,
  loadSubmissionHub,
  subscribeSubmissionHub,
  updateSubmissionCampaign,
  type SubmissionBundleReceipt,
  type SubmissionCampaign,
  type SubmissionHubData,
  type SubmissionPaperItem,
  type SubmissionStage,
} from '../../features/paper/submission-hub-client';
import { openProjectInPaperMode } from '../../features/paper/project-bridge';
import {
  defaultExportDirForVenue,
  formatDeadlineInputValue,
  parseDeadlineInput,
} from './model';
import {
  renderSubmissionHubView,
  type CampaignDraftForm,
  type SubmissionHubActions,
  type SubmissionHubVariant,
  type SubmissionHubViewState,
  type SubmissionSelection,
} from './view';

export type { SubmissionHubVariant, SubmissionSelection };
export { selectWorldHudDeadlineBadge } from './model';

export interface SubmissionHubPorts {
  readonly variant?: SubmissionHubVariant;
  readonly initialSelection?: SubmissionSelection;
  readonly translate?: (key: string, vars?: Record<string, string | number>) => string;
  readonly now?: () => number;
  readonly onClose?: () => void;
  readonly onOpenPaper?: (paper: SubmissionPaperItem) => void;
  readonly onLocateLead?: (leadConversationId: string) => void;
}

export interface SubmissionHubController {
  select(selection: SubmissionSelection): void;
  refresh(force?: boolean): void;
  dispose(): void;
}

interface RenderProps {
  state: SubmissionHubViewState;
  actions: SubmissionHubActions;
}

const submissionHubSurface = defineSurface<RenderProps, Record<string, never>>({
  id: 'submission-hub',
  owner: 'frontend/src/surfaces/submission-hub/index.ts',
  render: ({ state, actions }) => renderSubmissionHubView(state, actions),
});

function emptyForm(prefill?: { venue?: string; title?: string; targetCount?: number }): CampaignDraftForm {
  const venue = prefill?.venue || '';
  return {
    editingId: null,
    title: prefill?.title || '',
    venue,
    venueAliases: '',
    cycle: '',
    targetCount: prefill?.targetCount ? String(prefill.targetCount) : '5',
    abstractDeadline: '',
    submissionDeadline: '',
    deadlineTimezone: 'AoE',
    autoCollect: true,
    exportDir: venue ? defaultExportDirForVenue(venue) : '',
  };
}

function defaultSelectionForData(data: SubmissionHubData | null): SubmissionSelection {
  if (!data) return { kind: 'all' };
  const activeCampaign = data.campaigns.find(c => !c.archived) ?? data.campaigns[0];
  if (activeCampaign) return { kind: 'campaign', id: activeCampaign.id };
  const topVenue = data.smart_venue_groups.find(g => g.key !== 'unassigned') ?? data.smart_venue_groups[0];
  if (topVenue) return { kind: 'venue', key: topVenue.key };
  return { kind: 'all' };
}

export function mountSubmissionHub(
  host: HTMLElement,
  ports: SubmissionHubPorts = {},
): SubmissionHubController {
  const variant: SubmissionHubVariant = ports.variant ?? 'embedded';
  const translate = ports.translate ?? ((key, vars) => i18nT(key as never, vars as never));
  const now = ports.now ?? (() => Date.now());

  let disposed = false;
  let selection: SubmissionSelection | null = ports.initialSelection ?? null;
  let formOpen = false;
  let form: CampaignDraftForm = emptyForm();
  let formSaving = false;
  let formError: string | null = null;
  let exportDrawerOpen = false;
  let exportDirInput = '';
  let exportMarkPackaged = true;
  let collectingBusy: string | null = null;
  let lastReceipt: SubmissionBundleReceipt | null = null;
  let lastActionNotice: { tone: 'good' | 'bad'; text: string } | null = null;
  let expandedOpenReviewKey: string | null = null;
  let pinPickerOpen = false;

  let handle: SurfaceHandle<RenderProps> | null = null;

  const activeSelection = (data: SubmissionHubData | null): SubmissionSelection => {
    const cur = selection;
    if (!data) return cur ?? { kind: 'all' };
    if (cur) {
      if (cur.kind === 'campaign' && data.campaigns.some(c => c.id === cur.id)) {
        return cur;
      }
      if (cur.kind === 'venue' && data.smart_venue_groups.some(g => g.key === cur.key)) {
        return cur;
      }
      if (cur.kind === 'all') return cur;
    }
    selection = defaultSelectionForData(data);
    return selection;
  };

  const syncDefaultExportDir = (data: SubmissionHubData | null) => {
    if (!data) return;
    const sel = activeSelection(data);
    if (sel.kind === 'campaign') {
      const c = data.campaigns.find(item => item.id === sel.id);
      if (c) {
        exportDirInput = c.export_dir || defaultExportDirForVenue(c.venue);
      }
    } else if (sel.kind === 'venue') {
      const g = data.smart_venue_groups.find(item => item.key === sel.key);
      if (g) {
        exportDirInput = defaultExportDirForVenue(g.key === 'unassigned' ? 'papers' : g.venue);
      }
    } else if (!exportDirInput) {
      exportDirInput = '~/submissions/all-papers';
    }
  };

  const openPaper = (paper: SubmissionPaperItem) => {
    if (ports.onOpenPaper) {
      ports.onOpenPaper(paper);
      return;
    }
    openProjectInPaperMode({
      projectPath: paper.project_path,
      projectId: paper.project_id,
      manuscriptId: paper.manuscript_id,
      page: paper.page_count > 0 ? 1 : null,
      tab: 'overview',
    });
    if (variant === 'modal') ports.onClose?.();
  };

  const actions: SubmissionHubActions = {
    t: translate,
    onRefresh: () => {
      void loadSubmissionHub(true);
    },
    onClose: ports.onClose,
    onSelect: (next) => {
      selection = next;
      exportDrawerOpen = false;
      lastReceipt = null;
      lastActionNotice = null;
      pinPickerOpen = false;
      syncDefaultExportDir(getSubmissionHubState().data);
      paint();
    },
    onOpenCreateForm: (prefill) => {
      form = emptyForm(prefill);
      formError = null;
      formOpen = true;
      paint();
    },
    onOpenEditForm: (campaign: SubmissionCampaign) => {
      const tz = campaign.deadline_timezone || 'AoE';
      form = {
        editingId: campaign.id,
        title: campaign.title,
        venue: campaign.venue,
        venueAliases: campaign.venue_aliases.join(', '),
        cycle: campaign.cycle || '',
        targetCount: campaign.target_count ? String(campaign.target_count) : '',
        abstractDeadline: formatDeadlineInputValue(campaign.abstract_deadline_ms, tz),
        submissionDeadline: formatDeadlineInputValue(campaign.submission_deadline_ms, tz),
        deadlineTimezone: tz,
        autoCollect: campaign.auto_collect,
        exportDir: campaign.export_dir || defaultExportDirForVenue(campaign.venue),
      };
      formError = null;
      formOpen = true;
      paint();
    },
    onCancelForm: () => {
      formOpen = false;
      formError = null;
      paint();
    },
    onUpdateForm: (patch) => {
      form = { ...form, ...patch };
      if (patch.venue && !form.editingId && (!form.exportDir || form.exportDir.startsWith('~/submissions/'))) {
        form.exportDir = defaultExportDirForVenue(patch.venue);
      }
      paint();
    },
    onSubmitForm: () => {
      if (formSaving) return;
      const title = form.title.trim();
      const venue = form.venue.trim();
      if (!title || !venue) {
        formError = translate('paper.ddl.requiredTitleVenue');
        paint();
        return;
      }
      const parsedTarget = form.targetCount.trim() ? Number(form.targetCount.trim()) : null;
      const target_count = parsedTarget !== null && Number.isInteger(parsedTarget) && parsedTarget >= 1 && parsedTarget <= 100
        ? parsedTarget
        : null;
      const tz = form.deadlineTimezone || 'AoE';
      const payload = {
        title,
        venue,
        venue_aliases: form.venueAliases
          .split(',')
          .map(s => s.trim())
          .filter(Boolean),
        cycle: form.cycle.trim() || null,
        target_count,
        abstract_deadline_ms: parseDeadlineInput(form.abstractDeadline, tz),
        submission_deadline_ms: parseDeadlineInput(form.submissionDeadline, tz),
        deadline_timezone: tz,
        auto_collect: form.autoCollect,
        export_dir: form.exportDir.trim() || null,
      };
      formSaving = true;
      formError = null;
      paint();
      void (async () => {
        try {
          const saved = form.editingId
            ? await updateSubmissionCampaign(form.editingId, payload)
            : await createSubmissionCampaign(payload);
          if (disposed) return;
          selection = { kind: 'campaign', id: saved.id };
          formOpen = false;
          formSaving = false;
          syncDefaultExportDir(getSubmissionHubState().data);
          lastActionNotice = {
            tone: 'good',
            text: translate(form.editingId ? 'paper.ddl.updatedNotice' : 'paper.ddl.createdNotice', {
              title: saved.title,
              count: saved.collected_count,
            }),
          };
          paint();
        } catch (err) {
          if (disposed) return;
          formSaving = false;
          formError = err instanceof Error ? err.message : translate('paper.ddl.saveFailed');
          paint();
        }
      })();
    },
    onDeleteCampaign: (campaign) => {
      if (typeof window.confirm === 'function'
        && !window.confirm(translate('paper.ddl.deleteConfirm', { title: campaign.title }))) {
        return;
      }
      void deleteSubmissionCampaign(campaign.id).then(() => {
        if (disposed) return;
        selection = defaultSelectionForData(getSubmissionHubState().data);
        lastReceipt = null;
        lastActionNotice = {
          tone: 'good',
          text: translate('paper.ddl.deletedNotice', { title: campaign.title }),
        };
        paint();
      }).catch((err: unknown) => {
        if (disposed) return;
        lastActionNotice = {
          tone: 'bad',
          text: err instanceof Error ? err.message : translate('paper.ddl.saveFailed'),
        };
        paint();
      });
    },
    onToggleExportDrawer: () => {
      exportDrawerOpen = !exportDrawerOpen;
      if (exportDrawerOpen && !exportDirInput) {
        syncDefaultExportDir(getSubmissionHubState().data);
      }
      paint();
    },
    onExportDirChange: (val) => {
      exportDirInput = val;
      paint();
    },
    onExportMarkPackagedChange: (checked) => {
      exportMarkPackaged = checked;
      paint();
    },
    onDownloadBundleZip: () => {
      if (collectingBusy) return;
      const data = getSubmissionHubState().data;
      if (!data) return;
      const sel = activeSelection(data);
      collectingBusy = 'all-zip';
      lastActionNotice = null;
      paint();
      void (async () => {
        try {
          const res = sel.kind === 'campaign'
            ? await downloadCampaignBundleZip(sel.id)
            : sel.kind === 'venue'
              ? await downloadAdhocBundleZip({
                venueKey: sel.key,
                venue: data.smart_venue_groups.find(g => g.key === sel.key)?.venue,
              })
              : await downloadAdhocBundleZip({
                manuscriptKeys: data.all_papers.map(p => p.key),
                bundleName: 'all-papers-submission-bundle',
              });
          if (disposed) return;
          collectingBusy = null;
          lastActionNotice = {
            tone: 'good',
            text: translate('paper.ddl.zipDownloaded', { filename: res.filename }),
          };
          paint();
        } catch (err) {
          if (disposed) return;
          collectingBusy = null;
          lastActionNotice = {
            tone: 'bad',
            text: err instanceof Error ? err.message : translate('paper.ddl.collectFailed'),
          };
          paint();
        }
      })();
    },
    onExportBundleDir: () => {
      if (collectingBusy) return;
      const data = getSubmissionHubState().data;
      const exportDir = exportDirInput.trim();
      if (!data || !exportDir) return;
      const sel = activeSelection(data);
      collectingBusy = 'all-export';
      lastActionNotice = null;
      paint();
      void (async () => {
        try {
          const receipt = sel.kind === 'campaign'
            ? await exportCampaignBundleDir(sel.id, {
              exportDir,
              markPackaged: exportMarkPackaged,
            })
            : sel.kind === 'venue'
              ? await exportAdhocBundleDir({
                exportDir,
                venueKey: sel.key,
                venue: data.smart_venue_groups.find(g => g.key === sel.key)?.venue,
              })
              : await exportAdhocBundleDir({
                exportDir,
                manuscriptKeys: data.all_papers.map(p => p.key),
                bundleName: 'all-papers-submission-bundle',
              });
          if (disposed) return;
          collectingBusy = null;
          lastReceipt = receipt;
          exportDrawerOpen = false;
          lastActionNotice = {
            tone: 'good',
            text: translate('paper.ddl.exportDoneTitle', { count: receipt.paper_count }),
          };
          paint();
        } catch (err) {
          if (disposed) return;
          collectingBusy = null;
          lastActionNotice = {
            tone: 'bad',
            text: err instanceof Error ? err.message : translate('paper.ddl.collectFailed'),
          };
          paint();
        }
      })();
    },
    onDownloadSingleZip: (paper) => {
      if (collectingBusy) return;
      collectingBusy = `single:${paper.key}`;
      lastActionNotice = null;
      paint();
      void (async () => {
        try {
          const res = await downloadAdhocBundleZip({
            manuscriptKeys: [paper.key],
            venue: paper.normalized_venue?.display || paper.target_venue || undefined,
          });
          if (disposed) return;
          collectingBusy = null;
          lastActionNotice = {
            tone: 'good',
            text: translate('paper.ddl.zipDownloaded', { filename: res.filename }),
          };
          paint();
        } catch (err) {
          if (disposed) return;
          collectingBusy = null;
          lastActionNotice = {
            tone: 'bad',
            text: err instanceof Error ? err.message : translate('paper.ddl.collectFailed'),
          };
          paint();
        }
      })();
    },
    onOpenPaper: openPaper,
    onLocateLead: ports.onLocateLead,
    onToggleOpenReviewCard: (paperKey) => {
      expandedOpenReviewKey = expandedOpenReviewKey === paperKey ? null : paperKey;
      paint();
    },
    onCopyText: (text, label) => {
      const copyFn = navigator.clipboard?.writeText?.bind(navigator.clipboard);
      if (copyFn) {
        void copyFn(text).then(() => {
          toast(`${label} ✓`);
        }).catch(() => {
          toast(translate('paper.ddl.copyFailed'));
        });
      } else {
        toast(`${label} ✓`);
      }
    },
    onUpdatePaperStatus: (campaignId, paper, status: SubmissionStage) => {
      void updateSubmissionCampaign(campaignId, {
        manuscript_status: {
          key: paper.key,
          project_id: paper.project_id,
          manuscript_id: paper.manuscript_id,
          status,
        },
      }).catch((err: unknown) => {
        if (disposed) return;
        lastActionNotice = {
          tone: 'bad',
          text: err instanceof Error ? err.message : translate('paper.ddl.saveFailed'),
        };
        paint();
      });
    },
    onExcludePaper: (campaignId, paper) => {
      void updateSubmissionCampaign(campaignId, {
        exclude_manuscript: {
          project_id: paper.project_id,
          project_path: paper.project_path,
          manuscript_id: paper.manuscript_id,
        },
      }).catch((err: unknown) => {
        if (disposed) return;
        lastActionNotice = {
          tone: 'bad',
          text: err instanceof Error ? err.message : translate('paper.ddl.saveFailed'),
        };
        paint();
      });
    },
    onPinPaper: (campaignId, paper) => {
      void updateSubmissionCampaign(campaignId, {
        pin_manuscript: {
          project_id: paper.project_id,
          project_path: paper.project_path,
          manuscript_id: paper.manuscript_id,
        },
      }).then(() => {
        if (disposed) return;
        pinPickerOpen = false;
        paint();
      }).catch((err: unknown) => {
        if (disposed) return;
        lastActionNotice = {
          tone: 'bad',
          text: err instanceof Error ? err.message : translate('paper.ddl.saveFailed'),
        };
        paint();
      });
    },
    onTogglePinPicker: () => {
      pinPickerOpen = !pinPickerOpen;
      paint();
    },
  };

  function paint(): void {
    if (disposed) return;
    const store = getSubmissionHubState();
    const sel = activeSelection(store.data);
    if (!exportDirInput && store.data) syncDefaultExportDir(store.data);
    const viewState: SubmissionHubViewState = {
      variant,
      status: store.status,
      refreshing: store.refreshing,
      error: store.error,
      data: store.data,
      selection: sel,
      nowMs: now(),
      formOpen,
      form,
      formSaving,
      formError,
      exportDrawerOpen,
      exportDirInput,
      exportMarkPackaged,
      collectingBusy,
      lastReceipt,
      lastActionNotice,
      expandedOpenReviewKey,
      pinPickerOpen,
    };
    const props: RenderProps = { state: viewState, actions };
    if (!handle) {
      handle = submissionHubSurface.mount(host, props, {});
    } else {
      handle.update(props);
    }
  }

  const unsub = subscribeSubmissionHub(() => {
    if (!disposed) paint();
  });
  if (!ports.translate && !isI18nDomainLoaded('paper')) {
    void ensureI18nDomains('paper').then(() => {
      if (!disposed) paint();
    }).catch(() => {});
  }
  paint();
  const initialStore = getSubmissionHubState();
  if (initialStore.status === 'idle') {
    void loadSubmissionHub(false);
  }

  return {
    select(next) {
      selection = next;
      syncDefaultExportDir(getSubmissionHubState().data);
      paint();
    },
    refresh(force = true) {
      void loadSubmissionHub(force);
    },
    dispose() {
      if (disposed) return;
      disposed = true;
      unsub();
      handle?.dispose();
      handle = null;
    },
  };
}

let activeModalCleanup: (() => void) | null = null;

/** Open the DDL Smart Submission Hub as a centered dialog overlay (used from Paper Mode). */
export function openSubmissionHubModal(
  ports: Omit<SubmissionHubPorts, 'variant' | 'onClose'> = {},
): void {
  activeModalCleanup?.();
  const backdrop = document.createElement('div');
  backdrop.className = 'sh-modal-backdrop';
  backdrop.dataset.part = 'submission-hub-modal';

  const dialog = document.createElement('div');
  dialog.className = 'sh-modal-dialog';
  dialog.setAttribute('role', 'dialog');
  dialog.setAttribute('aria-modal', 'true');
  backdrop.append(dialog);

  const close = () => {
    ctrl.dispose();
    document.removeEventListener('keydown', onKeyDown);
    backdrop.remove();
    if (activeModalCleanup === close) activeModalCleanup = null;
  };
  const onKeyDown = (e: KeyboardEvent) => {
    if (e.key === 'Escape') close();
  };
  backdrop.addEventListener('click', (e) => {
    if (e.target === backdrop) close();
  });
  document.addEventListener('keydown', onKeyDown);

  const ctrl = mountSubmissionHub(dialog, {
    ...ports,
    variant: 'modal',
    onClose: close,
  });
  ctrl.refresh(true);
  activeModalCleanup = close;
  document.body.append(backdrop);
}
