import type { RouterOwnerDelegationState } from '../../api/router.generated';

type Action = RouterOwnerDelegationState['actions'][number];

export const delegationReceiptProjects = ['synthetic-paper', 'synthetic-slides'].map((project, index) => {
  const owner = 101 + index;
  const router = { conversationId: `router-${project}`, revision: 1, availability: 'available' as const };
  const grant: RouterOwnerDelegationState['grant'] = {
    version: 1, owner, state: 'granted', revision: 1, coverage: 'full',
    scopes: ['restart', 'conversation_control', 'owner_settings', 'project_lifecycle', 'project_repair', 'scheduler', 'lead_authority'],
    grantee: null, grantedAt: null, grantedBy: null, assurance: null,
    revokedAt: null, revokedBy: null, updatedAt: null,
  };
  const action: Action = {
    id: `od-${project}`, owner, scope: 'restart',
    requester: { kind: 'project_lead', conversationId: `lead-${project}`, bindingRevision: 2, tenant: null,
      turnId: `turn-${project}`, attemptId: `attempt-${project}` },
    reason: `Load the release for ${project}`, trigger: { kind: 'owner_message', turnId: `owner-${project}`, text: `Restart for ${project}` },
    target: { kind: 'server' },
    grantRevision: 1, grantedBy: null, requestedAt: 1700000001, updatedAt: 1700000001,
    status: 'accepted', code: null, detail: null,
  };
  const standing: RouterOwnerDelegationState = { grant, active: true, router, actions: [action] };
  const revoked: RouterOwnerDelegationState = {
    grant: { ...grant, state: 'revoked', revision: 8, revokedAt: 1700000002, updatedAt: 1700000002 },
    active: false, router,
    actions: [{ ...action, status: 'refused', updatedAt: 1700000003, code: 'owner_delegation_not_granted',
      detail: 'The owner revoked the leads\' standing delegation. Ask the owner to restore it. Nothing ran.' }],
  };
  return { project, standing, revoked };
});
