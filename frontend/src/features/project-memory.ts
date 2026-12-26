/**
 * Portable Repo-Native Project Memory workbench mounted inside the Project Coordinator
 * workspace drawer (`docs/PROJECT_MEMORY.md`).
 *
 * Supports:
 * - Reviewing & one-click confirming online compaction-distilled memories (`pending` -> `owner-stated`)
 * - Creating, editing (revision CAS), superseding, soft-deleting (tombstone), restoring, and purging cards
 * - Editing live `STATE.md` handoff and `RULES.md` standing rules (synced with online Lead `RuleBoard`)
 * - Syncing already-running online Coordinator compaction history into `.tofu/memory/`
 * - Exporting & importing portable server-migration bundles and adding the `AGENTS.md` 1-hop link
 */
import { createAlert, createButton } from '../ui';
import { t } from '../i18n';
import type {
  ProjectMemoryCard,
  ProjectMemoryGitMode,
  ProjectMemoryImportResponse,
  ProjectMemoryKind,
  ProjectMemoryMutationResponse,
  ProjectMemorySnapshotResponse,
  ProjectMemorySyncResponse,
} from '../api/endpoint-registry/project';

export interface ProjectMemoryPorts {
  read(path: string, signal?: AbortSignal): Promise<ProjectMemorySnapshotResponse>;
  mutate(body: Record<string, unknown>): Promise<ProjectMemoryMutationResponse>;
  sync(path: string, conversationId?: string): Promise<ProjectMemorySyncResponse>;
  exportBundle(path: string): Promise<{ bundle: Record<string, unknown> }>;
  importBundle(path: string, bundle: Record<string, unknown>): Promise<ProjectMemoryImportResponse>;
}

type SubView = 'active' | 'pending' | 'state' | 'inactive' | 'trash';

function el<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  className?: string,
  text?: string,
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

function splitLines(raw: string): string[] {
  return raw
    .split('\n')
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
}

function splitCsv(raw: string): string[] {
  return raw
    .split(',')
    .map((item) => item.trim())
    .filter((item) => item.length > 0);
}

export function createProjectMemoryPanel(
  ports: ProjectMemoryPorts,
  projectPath: string,
  valid: () => boolean,
): { el: HTMLElement; load(): Promise<void>; destroy(): void } {
  const root = el('div', 'ui-stack pm-panel');
  const statusBar = el('div', 'pm-status-bar');
  const toolbar = el('div', 'pm-toolbar');
  const feedback = el('div', 'pm-feedback');
  feedback.setAttribute('role', 'status');
  const subNav = el('div', 'pm-subnav');
  const filterRow = el('div', 'pm-filter-row');
  const composerHost = el('div', 'pm-composer-host');
  const content = el('div', 'ui-stack pm-content');
  root.append(statusBar, toolbar, feedback, subNav, filterRow, composerHost, content);

  let snapshot: ProjectMemorySnapshotResponse | null = null;
  let loaded = false;
  let busy = false;
  let subView: SubView = 'active';
  let kindFilter: ProjectMemoryKind | 'all' = 'all';
  let searchQuery = '';
  let showCreateForm = false;
  let editingId: string | null = null;
  let supersedingId: string | null = null;
  let flight: AbortController | null = null;
  let mutationEpoch = 0;

  const setFeedback = (message: string, variant: 'info' | 'warning' | 'success' = 'info') => {
    feedback.replaceChildren();
    if (!message) return;
    if (variant === 'warning') {
      feedback.append(createAlert({ variant: 'warning', title: t('projectMemory.errorTitle'), body: message }).el);
    } else {
      const note = el('small', `pm-note pm-note--${variant}`, message);
      feedback.append(note);
    }
  };

  function setControlsDisabled(disabled: boolean): void {
    const controls = root.querySelectorAll<HTMLButtonElement | HTMLInputElement | HTMLSelectElement | HTMLTextAreaElement>(
      'button, input, select, textarea',
    );
    for (const control of controls) {
      if (disabled) {
        if (!control.disabled) {
          control.dataset.pmBusyDisabled = '1';
          control.disabled = true;
        }
      } else if (control.dataset.pmBusyDisabled === '1') {
        delete control.dataset.pmBusyDisabled;
        control.disabled = false;
      }
    }
  }

  async function runAction<T>(fn: () => Promise<T>, onSuccess: (res: T) => void): Promise<void> {
    if (busy || !valid()) return;
    busy = true;
    mutationEpoch += 1;
    flight?.abort();
    flight = null;
    // Disable live controls in place so unsaved inline drafts survive while
    // the mutation is in flight or fails (e.g. 409 CAS mismatch / network error).
    setControlsDisabled(true);
    let succeeded = false;
    try {
      const res = await fn();
      if (!valid()) return;
      onSuccess(res);
      succeeded = true;
    } catch (error) {
      if (valid()) {
        setFeedback(error instanceof Error ? error.message : String(error), 'warning');
      }
    } finally {
      busy = false;
      if (valid()) {
        if (succeeded) {
          render();
        } else {
          setControlsDisabled(false);
        }
      }
    }
  }

  async function load(): Promise<void> {
    if (!valid()) return;
    flight?.abort();
    flight = new AbortController();
    const signal = flight.signal;
    const epoch = mutationEpoch;
    if (!loaded) {
      content.replaceChildren(el('p', 'pm-muted', t('projectMemory.loading')));
    }
    try {
      const next = await ports.read(projectPath, signal);
      if (!valid() || signal.aborted || epoch !== mutationEpoch) return;
      snapshot = next;
      loaded = true;
      render();
    } catch (error) {
      if (!valid() || signal.aborted || epoch !== mutationEpoch) return;
      setFeedback(error instanceof Error ? error.message : String(error), 'warning');
    }
  }

  function renderStatusAndToolbar(): void {
    statusBar.replaceChildren();
    toolbar.replaceChildren();
    if (!snapshot) return;

    const uid = snapshot.manifest.project_uid || t('projectMemory.uninitialized');
    const summary = el(
      'div',
      'pm-summary-line',
      t('projectMemory.summaryLine', {
        active: snapshot.counts.active,
        pending: snapshot.counts.pendingReview,
        rules: snapshot.counts.rules,
        trash: snapshot.counts.trash,
      }),
    );
    const uidEl = el('small', 'pm-uid', `UID: ${uid} · .tofu/memory/`);

    const modeWrap = el('label', 'pm-mode-wrap');
    modeWrap.append(el('small', undefined, `${t('projectMemory.gitMode')}: `));
    const modeSelect = document.createElement('select');
    modeSelect.className = 'pm-select';
    modeSelect.disabled = busy;
    for (const [val, label] of [
      ['tracked', t('projectMemory.gitModeTracked')],
      ['local_untracked', t('projectMemory.gitModeLocal')],
      ['shadow_repo', t('projectMemory.gitModeShadow')],
    ] as const) {
      const opt = document.createElement('option');
      opt.value = val;
      opt.textContent = label;
      opt.selected = snapshot.manifest.git_mode === val;
      modeSelect.append(opt);
    }
    modeSelect.addEventListener('change', () => {
      const gitMode = modeSelect.value as ProjectMemoryGitMode;
      void runAction(
        () => ports.mutate({ path: projectPath, action: 'git_mode', gitMode }),
        (res) => {
          snapshot = res.snapshot;
          setFeedback(t('projectMemory.gitModeSaved'), 'success');
        },
      );
    });
    modeWrap.append(modeSelect);
    statusBar.append(summary, uidEl, modeWrap);

    const syncBtn = createButton({
      label: t('projectMemory.syncFromLead'),
      size: 'sm',
      variant: 'primary',
      disabled: busy,
      onClick: () => {
        void runAction(
          () => ports.sync(projectPath),
          (res) => {
            snapshot = res.snapshot;
            const created = res.report.created_ids.length;
            const rules = res.report.rules_synced;
            setFeedback(
              t('projectMemory.syncDone', { created, rules }),
              'success',
            );
          },
        );
      },
    });
    const addBtn = createButton({
      label: showCreateForm ? t('projectMemory.cancel') : t('projectMemory.addMemory'),
      size: 'sm',
      variant: 'secondary',
      disabled: busy,
      onClick: () => {
        showCreateForm = !showCreateForm;
        editingId = null;
        supersedingId = null;
        render();
      },
    });
    const exportBtn = createButton({
      label: t('projectMemory.exportBundle'),
      size: 'sm',
      variant: 'ghost',
      disabled: busy,
      onClick: () => {
        void runAction(
          () => ports.exportBundle(projectPath),
          (res) => {
            const blob = new Blob([JSON.stringify(res.bundle, null, 2)], { type: 'application/json' });
            const url = URL.createObjectURL(blob);
            const a = document.createElement('a');
            const name = (snapshot?.manifest.project_name || 'project').replace(/[^a-zA-Z0-9._-]/g, '_');
            a.href = url;
            a.download = `${name}-project-memory-bundle.json`;
            a.click();
            URL.revokeObjectURL(url);
            setFeedback(t('projectMemory.exported'), 'success');
          },
        );
      },
    });
    const importInput = document.createElement('input');
    importInput.type = 'file';
    importInput.accept = 'application/json,.json';
    importInput.hidden = true;
    importInput.addEventListener('change', () => {
      const file = importInput.files?.[0];
      importInput.value = '';
      if (!file) return;
      void runAction(
        async () => {
          const raw = await file.text();
          let parsed: unknown;
          try {
            parsed = JSON.parse(raw);
          } catch {
            throw new Error('Invalid JSON bundle file');
          }
          if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
            throw new Error('Project memory bundle must be a JSON object');
          }
          const rec = parsed as Record<string, unknown>;
          const bundle = (rec.bundle && typeof rec.bundle === 'object' && !Array.isArray(rec.bundle)
            ? rec.bundle
            : rec) as Record<string, unknown>;
          return ports.importBundle(projectPath, bundle);
        },
        (res) => {
          snapshot = res.snapshot;
          setFeedback(
            t('projectMemory.imported', {
              added: res.report.items_imported,
              updated: res.report.items_updated,
              tombstoned: res.report.items_skipped_tombstoned,
            }),
            'success',
          );
        },
      );
    });
    const importBtn = createButton({
      label: t('projectMemory.importBundle'),
      size: 'sm',
      variant: 'ghost',
      disabled: busy,
      onClick: () => importInput.click(),
    });
    const linkBtn = createButton({
      label: t('projectMemory.linkAgentsMd'),
      size: 'sm',
      variant: 'ghost',
      disabled: busy,
      onClick: () => {
        void runAction(
          () => ports.mutate({ path: projectPath, action: 'init_agents_link' }),
          (res) => {
            snapshot = res.snapshot;
            const added = Boolean((res.result as { added?: boolean } | null)?.added);
            setFeedback(
              added ? t('projectMemory.agentsLinked') : t('projectMemory.agentsAlreadyLinked'),
              'success',
            );
          },
        );
      },
    });
    toolbar.append(syncBtn, addBtn, exportBtn, importBtn, importInput, linkBtn);
  }

  function renderSubNavAndFilters(): void {
    subNav.replaceChildren();
    filterRow.replaceChildren();
    if (!snapshot) return;

    const navEntries: [SubView, string][] = [
      ['active', `${t('projectMemory.viewActive')} (${snapshot.counts.active})`],
      ['pending', `${t('projectMemory.viewPending')} (${snapshot.counts.pendingReview})`],
      ['state', `${t('projectMemory.viewStateRules')} (${snapshot.counts.rules})`],
      ['inactive', `${t('projectMemory.viewHistory')} (${snapshot.counts.inactive})`],
      ['trash', `${t('projectMemory.viewTrash')} (${snapshot.counts.trash})`],
    ];
    for (const [id, label] of navEntries) {
      const btn = createButton({
        label,
        size: 'sm',
        variant: subView === id ? 'secondary' : 'ghost',
        onClick: () => {
          subView = id;
          editingId = null;
          supersedingId = null;
          render();
        },
      });
      btn.setAttribute('aria-pressed', String(subView === id));
      if (id === 'pending' && snapshot.counts.pendingReview > 0) {
        btn.classList.add('pm-pending-highlight');
      }
      subNav.append(btn);
    }

    if (subView === 'active' || subView === 'pending' || subView === 'inactive') {
      const searchInput = document.createElement('input');
      searchInput.type = 'search';
      searchInput.className = 'pm-input';
      searchInput.placeholder = t('projectMemory.searchPlaceholder');
      searchInput.value = searchQuery;
      searchInput.addEventListener('input', () => {
        searchQuery = searchInput.value;
        renderContent();
      });

      const kindSelect = document.createElement('select');
      kindSelect.className = 'pm-select';
      for (const [val, label] of [
        ['all', t('projectMemory.kindAll')],
        ['decision', t('projectMemory.kindDecision')],
        ['lesson', t('projectMemory.kindLesson')],
        ['context', t('projectMemory.kindContext')],
        ['digest', t('projectMemory.kindDigest')],
      ] as const) {
        const opt = document.createElement('option');
        opt.value = val;
        opt.textContent = label;
        opt.selected = kindFilter === val;
        kindSelect.append(opt);
      }
      kindSelect.addEventListener('change', () => {
        kindFilter = kindSelect.value as ProjectMemoryKind | 'all';
        renderContent();
      });
      filterRow.append(searchInput, kindSelect);
    }
  }

  function renderCreateForm(): void {
    composerHost.replaceChildren();
    if (!showCreateForm) return;
    const form = el('form', 'pm-form');
    const row1 = el('div', 'pm-form-row');
    const kindSelect = document.createElement('select');
    kindSelect.className = 'pm-select';
    for (const [val, label] of [
      ['decision', t('projectMemory.kindDecision')],
      ['lesson', t('projectMemory.kindLesson')],
      ['context', t('projectMemory.kindContext')],
      ['digest', t('projectMemory.kindDigest')],
    ] as const) {
      const opt = document.createElement('option');
      opt.value = val;
      opt.textContent = label;
      kindSelect.append(opt);
    }
    const titleInput = document.createElement('input');
    titleInput.className = 'pm-input';
    titleInput.required = true;
    titleInput.placeholder = t('projectMemory.titlePlaceholder');
    row1.append(kindSelect, titleInput);

    const bodyInput = document.createElement('textarea');
    bodyInput.className = 'pm-textarea';
    bodyInput.rows = 4;
    bodyInput.required = true;
    bodyInput.placeholder = t('projectMemory.bodyPlaceholder');

    const row2 = el('div', 'pm-form-row');
    const tagsInput = document.createElement('input');
    tagsInput.className = 'pm-input';
    tagsInput.placeholder = t('projectMemory.tagsPlaceholder');
    const pathsInput = document.createElement('input');
    pathsInput.className = 'pm-input';
    pathsInput.placeholder = t('projectMemory.pathsPlaceholder');
    row2.append(tagsInput, pathsInput);

    const actions = el('div', 'pm-form-actions');
    const saveBtn = createButton({ label: t('projectMemory.save'), size: 'sm', variant: 'primary', type: 'submit', disabled: busy });
    const cancelBtn = createButton({
      label: t('projectMemory.cancel'),
      size: 'sm',
      variant: 'ghost',
      onClick: () => {
        showCreateForm = false;
        render();
      },
    });
    actions.append(saveBtn, cancelBtn);
    form.append(row1, bodyInput, row2, actions);
    form.addEventListener('submit', (event) => {
      event.preventDefault();
      void runAction(
        () => ports.mutate({
          path: projectPath,
          action: 'create',
          kind: kindSelect.value,
          title: titleInput.value.trim(),
          body: bodyInput.value.trim(),
          tags: splitCsv(tagsInput.value),
          relatedPaths: splitCsv(pathsInput.value),
        }),
        (res) => {
          snapshot = res.snapshot;
          showCreateForm = false;
          subView = 'active';
          setFeedback(t('projectMemory.saved'), 'success');
        },
      );
    });
    composerHost.append(form);
  }

  function renderStateAndRules(): void {
    if (!snapshot) return;
    const state = snapshot.state;

    // 1. Live STATE.md editor
    const stateCard = el('section', 'pm-card pm-state-card');
    stateCard.append(el('h3', undefined, t('projectMemory.stateHeading')));
    const form = el('form', 'pm-form');

    const objLabel = el('label', 'pm-field-label', t('projectMemory.objectiveLabel'));
    const objInput = document.createElement('textarea');
    objInput.className = 'pm-textarea';
    objInput.rows = 2;
    objInput.value = state.objective;

    const focusLabel = el('label', 'pm-field-label', t('projectMemory.activeFocusLabel'));
    const focusInput = document.createElement('textarea');
    focusInput.className = 'pm-textarea';
    focusInput.rows = 2;
    focusInput.value = state.active_focus.join('\n');

    const threadsLabel = el('label', 'pm-field-label', t('projectMemory.openThreadsLabel'));
    const threadsInput = document.createElement('textarea');
    threadsInput.className = 'pm-textarea';
    threadsInput.rows = 2;
    threadsInput.value = state.open_threads.join('\n');

    const blockersLabel = el('label', 'pm-field-label', t('projectMemory.blockersLabel'));
    const blockersInput = document.createElement('textarea');
    blockersInput.className = 'pm-textarea';
    blockersInput.rows = 2;
    blockersInput.value = state.blockers.join('\n');

    const saveStateBtn = createButton({
      label: t('projectMemory.saveState'),
      size: 'sm',
      variant: 'primary',
      type: 'submit',
      disabled: busy,
    });
    form.append(
      objLabel, objInput,
      focusLabel, focusInput,
      threadsLabel, threadsInput,
      blockersLabel, blockersInput,
      saveStateBtn,
    );
    form.addEventListener('submit', (event) => {
      event.preventDefault();
      void runAction(
        () => ports.mutate({
          path: projectPath,
          action: 'state',
          expectedRevision: state.revision,
          objective: objInput.value,
          activeFocus: splitLines(focusInput.value),
          openThreads: splitLines(threadsInput.value),
          blockers: splitLines(blockersInput.value),
        }),
        (res) => {
          snapshot = res.snapshot;
          setFeedback(t('projectMemory.stateSaved'), 'success');
        },
      );
    });
    stateCard.append(form);
    if (state.compaction_snapshot) {
      const snapBox = el('div', 'pm-compaction-box');
      snapBox.append(
        el('strong', undefined, t('projectMemory.compactionSnapshot')),
        el('pre', 'pm-pre', state.compaction_snapshot),
      );
      stateCard.append(snapBox);
    }

    // 2. Standing Rules (RULES.md <-> RuleBoard)
    const rulesCard = el('section', 'pm-card pm-rules-card');
    rulesCard.append(el('h3', undefined, t('projectMemory.rulesHeading')));
    if (snapshot.rules.length === 0) {
      rulesCard.append(el('p', 'pm-muted', t('projectMemory.noRules')));
    } else {
      const list = el('ul', 'pm-rule-list');
      for (const rule of snapshot.rules) {
        const li = el('li', 'pm-rule-row');
        const info = el('div', 'pm-rule-info');
        const head = el('div', 'pm-badges');
        head.append(el('code', 'pm-rule-key', rule.key), el('span', 'pm-badge', rule.trust));
        if (rule.owner_locked) head.append(el('span', 'pm-badge pm-badge--lock', t('projectMemory.ownerLocked')));
        info.append(head, el('p', undefined, rule.value));
        const removeBtn = createButton({
          label: t('projectMemory.delete'),
          size: 'sm',
          variant: 'ghost',
          disabled: busy,
          onClick: () => {
            void runAction(
              () => ports.mutate({ path: projectPath, action: 'rule', op: 'remove', key: rule.key }),
              (res) => {
                snapshot = res.snapshot;
                setFeedback(t('projectMemory.ruleRemoved', { key: rule.key }), 'success');
              },
            );
          },
        });
        li.append(info, removeBtn);
        list.append(li);
      }
      rulesCard.append(list);
    }

    const addRuleForm = el('form', 'pm-form pm-form-row');
    const keyInput = document.createElement('input');
    keyInput.className = 'pm-input';
    keyInput.required = true;
    keyInput.pattern = '[a-z0-9_.-]{1,64}';
    keyInput.placeholder = t('projectMemory.ruleKeyPlaceholder');
    const valInput = document.createElement('input');
    valInput.className = 'pm-input';
    valInput.required = true;
    valInput.placeholder = t('projectMemory.ruleValuePlaceholder');
    const addRuleBtn = createButton({
      label: t('projectMemory.addRule'),
      size: 'sm',
      variant: 'secondary',
      type: 'submit',
      disabled: busy,
    });
    addRuleForm.append(keyInput, valInput, addRuleBtn);
    addRuleForm.addEventListener('submit', (event) => {
      event.preventDefault();
      void runAction(
        () => ports.mutate({
          path: projectPath,
          action: 'rule',
          op: 'set',
          key: keyInput.value.trim().toLowerCase(),
          value: valInput.value.trim(),
        }),
        (res) => {
          snapshot = res.snapshot;
          setFeedback(t('projectMemory.ruleSaved'), 'success');
        },
      );
    });
    rulesCard.append(addRuleForm);
    content.append(stateCard, rulesCard);
  }

  function renderCard(card: ProjectMemoryCard, inTrash: boolean): HTMLElement {
    const article = el('article', 'pm-card');
    article.dataset.memoryId = card.id;
    const header = el('div', 'pm-card-head');
    const titleWrap = el('div', 'pm-card-title-wrap');
    titleWrap.append(el('strong', undefined, card.title));

    const badges = el('div', 'pm-badges');
    badges.append(
      el('span', 'pm-badge', card.kind),
      el('span', 'pm-badge', card.trust),
      el('span', 'pm-badge', `rev ${card.revision}`),
    );
    if (card.owner_locked) {
      badges.append(el('span', 'pm-badge pm-badge--lock', t('projectMemory.ownerLocked')));
    }
    if (card.review_state === 'pending') {
      badges.append(el('span', 'pm-badge pm-badge--pending', t('projectMemory.pendingReview')));
    }
    if (card.status !== 'active' && !inTrash) {
      badges.append(el('span', 'pm-badge pm-badge--muted', card.status));
    }
    const stale = snapshot?.staleAnchorsById?.[card.id] || [];
    if (stale.length > 0 && !inTrash) {
      badges.append(
        el(
          'span',
          'pm-badge pm-badge--warn',
          `${t('projectMemory.staleAnchor')}: ${stale.map((s) => s.path).join(', ')}`,
        ),
      );
    }
    titleWrap.append(badges);

    const actions = el('div', 'pm-card-actions');
    if (inTrash) {
      actions.append(
        createButton({
          label: t('projectMemory.restore'),
          size: 'sm',
          variant: 'secondary',
          disabled: busy,
          onClick: () => {
            void runAction(
              () => ports.mutate({ path: projectPath, action: 'restore', id: card.id }),
              (res) => {
                snapshot = res.snapshot;
                setFeedback(t('projectMemory.restored'), 'success');
              },
            );
          },
        }),
        createButton({
          label: t('projectMemory.purge'),
          size: 'sm',
          variant: 'ghost',
          disabled: busy,
          onClick: () => {
            void runAction(
              () => ports.mutate({ path: projectPath, action: 'purge', id: card.id }),
              (res) => {
                snapshot = res.snapshot;
                setFeedback(t('projectMemory.purged'), 'success');
              },
            );
          },
        }),
      );
    } else {
      if (card.review_state === 'pending' && card.status === 'active') {
        actions.append(
          createButton({
            label: t('projectMemory.confirm'),
            size: 'sm',
            variant: 'primary',
            disabled: busy,
            onClick: () => {
              void runAction(
                () => ports.mutate({
                  path: projectPath,
                  action: 'confirm',
                  id: card.id,
                  expectedRevision: card.revision,
                  ownerStated: true,
                }),
                (res) => {
                  snapshot = res.snapshot;
                  setFeedback(t('projectMemory.confirmed'), 'success');
                },
              );
            },
          }),
        );
      }
      actions.append(
        createButton({
          label: t('projectMemory.edit'),
          size: 'sm',
          variant: 'ghost',
          disabled: busy,
          onClick: () => {
            editingId = editingId === card.id ? null : card.id;
            supersedingId = null;
            renderContent();
          },
        }),
      );
      if (card.status === 'active') {
        actions.append(
          createButton({
            label: t('projectMemory.supersede'),
            size: 'sm',
            variant: 'ghost',
            disabled: busy,
            onClick: () => {
              supersedingId = supersedingId === card.id ? null : card.id;
              editingId = null;
              renderContent();
            },
          }),
        );
      }
      actions.append(
        createButton({
          label: t('projectMemory.delete'),
          size: 'sm',
          variant: 'ghost',
          disabled: busy,
          onClick: () => {
            void runAction(
              () => ports.mutate({
                path: projectPath,
                action: 'delete',
                id: card.id,
                expectedRevision: card.revision,
                reason: 'deleted by owner',
              }),
              (res) => {
                snapshot = res.snapshot;
                setFeedback(t('projectMemory.deleted'), 'success');
              },
            );
          },
        }),
      );
    }
    header.append(titleWrap, actions);
    article.append(header);

    const metaBits = [card.id];
    if (card.tags.length > 0) metaBits.push(`#${card.tags.join(' #')}`);
    if (card.related_paths.length > 0) metaBits.push(card.related_paths.join(', '));
    if (card.superseded_by) metaBits.push(`-> ${card.superseded_by}`);
    article.append(el('small', 'pm-meta', metaBits.join(' · ')));

    const bodyPre = el('div', 'pm-card-body', card.body);
    article.append(bodyPre);

    if (editingId === card.id && !inTrash) {
      const form = el('form', 'pm-form pm-inline-form');
      const titleIn = document.createElement('input');
      titleIn.className = 'pm-input';
      titleIn.value = card.title;
      titleIn.required = true;
      const bodyIn = document.createElement('textarea');
      bodyIn.className = 'pm-textarea';
      bodyIn.rows = 4;
      bodyIn.value = card.body;
      bodyIn.required = true;
      const tagsIn = document.createElement('input');
      tagsIn.className = 'pm-input';
      tagsIn.value = card.tags.join(', ');
      tagsIn.placeholder = t('projectMemory.tagsPlaceholder');
      const pathsIn = document.createElement('input');
      pathsIn.className = 'pm-input';
      pathsIn.value = card.related_paths.join(', ');
      pathsIn.placeholder = t('projectMemory.pathsPlaceholder');
      const row = el('div', 'pm-form-actions');
      row.append(
        createButton({ label: t('projectMemory.save'), size: 'sm', variant: 'primary', type: 'submit', disabled: busy }),
        createButton({
          label: t('projectMemory.cancel'),
          size: 'sm',
          variant: 'ghost',
          onClick: () => {
            editingId = null;
            renderContent();
          },
        }),
      );
      form.append(titleIn, bodyIn, tagsIn, pathsIn, row);
      form.addEventListener('submit', (event) => {
        event.preventDefault();
        void runAction(
          () => ports.mutate({
            path: projectPath,
            action: 'update',
            id: card.id,
            expectedRevision: card.revision,
            title: titleIn.value.trim(),
            body: bodyIn.value.trim(),
            tags: splitCsv(tagsIn.value),
            relatedPaths: splitCsv(pathsIn.value),
          }),
          (res) => {
            snapshot = res.snapshot;
            editingId = null;
            setFeedback(t('projectMemory.saved'), 'success');
          },
        );
      });
      article.append(form);
    }

    if (supersedingId === card.id && !inTrash) {
      const form = el('form', 'pm-form pm-inline-form');
      const titleIn = document.createElement('input');
      titleIn.className = 'pm-input';
      titleIn.required = true;
      titleIn.placeholder = t('projectMemory.supersedeTitlePlaceholder');
      const bodyIn = document.createElement('textarea');
      bodyIn.className = 'pm-textarea';
      bodyIn.rows = 3;
      bodyIn.required = true;
      bodyIn.placeholder = t('projectMemory.bodyPlaceholder');
      const reasonIn = document.createElement('input');
      reasonIn.className = 'pm-input';
      reasonIn.placeholder = t('projectMemory.supersedeReasonPlaceholder');
      const row = el('div', 'pm-form-actions');
      row.append(
        createButton({ label: t('projectMemory.confirmSupersede'), size: 'sm', variant: 'primary', type: 'submit', disabled: busy }),
        createButton({
          label: t('projectMemory.cancel'),
          size: 'sm',
          variant: 'ghost',
          onClick: () => {
            supersedingId = null;
            renderContent();
          },
        }),
      );
      form.append(titleIn, bodyIn, reasonIn, row);
      form.addEventListener('submit', (event) => {
        event.preventDefault();
        void runAction(
          () => ports.mutate({
            path: projectPath,
            action: 'supersede',
            id: card.id,
            kind: card.kind,
            title: titleIn.value.trim(),
            body: bodyIn.value.trim(),
            reason: reasonIn.value.trim() || 'superseded by owner',
            tags: card.tags,
            relatedPaths: card.related_paths,
          }),
          (res) => {
            snapshot = res.snapshot;
            supersedingId = null;
            setFeedback(t('projectMemory.superseded'), 'success');
          },
        );
      });
      article.append(form);
    }

    return article;
  }

  function renderContent(): void {
    content.replaceChildren();
    if (!snapshot) {
      content.append(el('p', 'pm-muted', t('projectMemory.loading')));
      return;
    }
    if (subView === 'state') {
      renderStateAndRules();
      return;
    }
    if (subView === 'trash') {
      if (snapshot.trashItems.length === 0) {
        content.append(el('p', 'pm-muted', t('projectMemory.trashEmpty')));
        return;
      }
      for (const card of snapshot.trashItems) {
        content.append(renderCard(card, true));
      }
      return;
    }

    const q = searchQuery.trim().toLowerCase();
    const filtered = snapshot.items.filter((card) => {
      const isActive = card.status === 'active' && card.review_state !== 'rejected';
      if (subView === 'active' && !isActive) return false;
      if (subView === 'pending' && !(isActive && card.review_state === 'pending')) return false;
      if (subView === 'inactive' && isActive) return false;
      if (kindFilter !== 'all' && card.kind !== kindFilter) return false;
      if (q) {
        const hay = `${card.id} ${card.title} ${card.summary} ${card.body} ${card.tags.join(' ')}`.toLowerCase();
        if (!hay.includes(q)) return false;
      }
      return true;
    });

    if (filtered.length === 0) {
      content.append(el('p', 'pm-muted', t('projectMemory.empty')));
      return;
    }
    for (const card of filtered) {
      content.append(renderCard(card, false));
    }
  }

  function render(): void {
    renderStatusAndToolbar();
    renderSubNavAndFilters();
    renderCreateForm();
    renderContent();
  }

  function destroy(): void {
    flight?.abort();
    flight = null;
  }

  return { el: root, load, destroy };
}
