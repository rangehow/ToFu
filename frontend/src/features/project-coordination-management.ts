/** Advanced coordinator management. Replacement is a revision-bound explicit
 * confirmation, never context maintenance. Uncertain writes only offer a read.
 */
import { createAlert, createButton, createDialog, createDisclosureSummary } from '../ui';
import { t } from '../i18n';
import type { CoordinationBinding } from '../api/project-coordination.generated';
import type { ProjectCoordinationPorts } from './project-coordination';
import { createCoordinationReference } from './project-coordination-reference';
import type { FollowUpAction, ProjectFollowUp } from '../api/endpoint-registry/project';

const text = (value: string, tag = 'p') => { const node = document.createElement(tag); node.textContent = value; return node; };
export function createCoordinationManagement(ports: ProjectCoordinationPorts, options: {
  binding(): CoordinationBinding; valid(): boolean; refresh(): Promise<boolean>;
  inspect?(id: string): void; diagnose?(id: string): void;
}) {
  const root = document.createElement('section'); root.className = 'coordination-management';
  let pending = false, disposed = false;
  let confirmation: ReturnType<typeof createDialog> | undefined;
  const feedback = document.createElement('div'); feedback.setAttribute('role', 'status');
  const context = document.createElement('section'); context.className = 'coordination-management-section';
  context.append(text(t('projectCoordination.context.title'), 'h3'), text(t('projectCoordination.context.help')),
    text(t('projectCoordination.context.unavailable'), 'small'));
  const diagnose = createButton({ label: t('projectCoordination.context.diagnose'), size: 'sm', onClick: () => {
    const binding = options.binding();
    if (options.valid() && binding.availability === 'available') options.diagnose?.(binding.conversationId);
  } });
  diagnose.disabled = !options.diagnose || options.binding().availability !== 'available';
  context.append(diagnose);

  const replacement = document.createElement('section'); replacement.className = 'coordination-management-section';
  replacement.append(text(t('projectCoordination.replacement.title'), 'h3'), text(t('projectCoordination.replacement.hint')));
  const replace = createButton({ label: t('projectCoordination.replace'), variant: 'danger', size: 'sm', onClick: async () => {
    if (!ports.create || !options.valid() || disposed || pending) return;
    const expected = options.binding(); pending = true; replace.disabled = true;
    const body = document.createElement('div'); body.className = 'coordination-management-section';
    body.append(text(t('projectCoordination.replacement.impact')),
      createCoordinationReference({ conversationId: expected.conversationId }, 'replacement', options.inspect));
    confirmation = createDialog({ title: t('projectCoordination.replacement.confirmTitle'), body,
      actions: [{ id: 'cancel', label: t('projectCoordination.replacement.cancel') },
        { id: 'replace', label: t('projectCoordination.replacement.confirm'), variant: 'danger' }] });
    document.body.append(confirmation.el);
    const action = await confirmation.open(); confirmation.el.remove(); confirmation = undefined;
    if (action !== 'replace' || !options.valid() || disposed) { pending = false; replace.disabled = !ports.create; return; }
    feedback.replaceChildren(text(t('projectCoordination.loading')));
    try {
      const fresh = await ports.binding(ports.path);
      if (!options.valid() || disposed) return;
      if (fresh.revision !== expected.revision || fresh.conversationId !== expected.conversationId) {
        throw new Error(t('projectCoordination.replacement.changed'));
      }
      await ports.create(ports.path, expected.revision);
      if (!options.valid() || disposed) return;
      feedback.replaceChildren(text(t('projectCoordination.replacement.done')));
      await options.refresh();
    } catch (error) {
      if (!options.valid() || disposed) return;
      feedback.replaceChildren(createAlert({ variant: 'warning', title: t('projectCoordination.replacement.uncertain'),
        body: error instanceof Error ? error.message : String(error) }).el);
      const retry = createButton({ label: t('projectCoordination.retry'), size: 'sm', onClick: async () => {
        if (!options.valid() || disposed) return;
        retry.disabled = true;
        const read = await options.refresh();
        if (disposed) return;
        retry.disabled = false;
        if (read) { feedback.replaceChildren(); replace.disabled = !ports.create; }
      } });
      feedback.append(retry);
      return; // Read status before offering another separately confirmed write.
    } finally { pending = false; }
    replace.disabled = !ports.create;
  } });
  replace.disabled = !ports.create;
  replacement.append(replace, feedback); root.append(context, replacement);
  const followUp = ports.followUp;
  if (followUp) {
    const section = document.createElement('details');
    section.className = 'coordination-management-section';
    const status = document.createElement('div');
    status.setAttribute('role', 'status');
    section.append(createDisclosureSummary(document, t('projectCoordination.followUp.title')), status);
    root.prepend(section);
    const actionLabels = {
      pause: 'projectCoordination.followUp.pause',
      archive: 'projectCoordination.followUp.archive',
      resume: 'projectCoordination.followUp.resume',
    } as const;
    const stateLabels = {
      active: 'projectCoordination.followUp.active',
      paused: 'projectCoordination.followUp.paused',
      archiving: 'projectCoordination.followUp.archiving',
      archived: 'projectCoordination.followUp.archived',
    } as const;
    let loading = false;
    const errorMessage = (err: unknown) => err instanceof Error ? err.message : String(err);
    const show = (state: ProjectFollowUp) => {
      if (disposed || !options.valid()) return;
      status.replaceChildren(text(t(stateLabels[state.state]), 'strong'));
      if (state.reason) status.append(text(state.reason));
      if (state.openNodes.length || state.openDecisionIds.length || state.openAssignmentIds.length) {
        const outstanding = document.createElement('ul');
        for (const node of state.openNodes) outstanding.append(text(node.title || node.nodeId, 'li'));
        for (const decision of state.openDecisionIds) outstanding.append(text(decision, 'li'));
        for (const assignment of state.openAssignmentIds) outstanding.append(text(assignment, 'li'));
        status.append(outstanding);
      }
      const actions: FollowUpAction[] = state.state === 'active' ? ['pause', 'archive']
        : state.state === 'paused' ? ['resume', 'archive'] : ['resume'];
      const reason = document.createElement('input');
      reason.type = 'text';
      reason.maxLength = 4096;
      reason.placeholder = t('projectCoordination.followUp.reason');
      reason.setAttribute('aria-label', reason.placeholder);
      status.append(reason);
      for (const action of actions) {
        const button = createButton({ label: t(actionLabels[action]), size: 'sm', onClick: async () => {
          if (loading || disposed || !options.valid() || !reason.value.trim()) return;
          loading = true;
          try { show(await followUp.change(ports.path, action, state.revision, reason.value.trim())); }
          catch (err) { showError(err); }
          finally { loading = false; }
        } });
        button.disabled = true;
        reason.addEventListener('input', () => { button.disabled = !reason.value.trim(); });
        status.append(button);
      }
    };
    const read = async () => {
      if (loading || disposed || !options.valid()) return;
      loading = true;
      status.replaceChildren(text(t('projectCoordination.loading')));
      try { show(await followUp.read(ports.path)); }
      catch (err) { showError(err); }
      finally { loading = false; }
    };
    const showError = (err: unknown) => {
      if (disposed || !options.valid()) return;
      status.replaceChildren(text(errorMessage(err)), createButton({
        label: t('projectCoordination.retry'), size: 'sm', onClick: read,
      }));
    };
    section.addEventListener('toggle', () => { if (section.open) void read(); });
  }
  return { el: root, destroy() { disposed = true; confirmation?.close(); confirmation?.el.remove(); } };
}
