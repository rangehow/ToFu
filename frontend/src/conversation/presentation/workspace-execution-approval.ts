/** Read the Home's execution approval request from a preflight or refused command. */
import { toolEffectOutcome } from './tool-effect-presentation';

const APPROVAL_CODE = 'workspace_execution_approval_required';

// Resource Fabric's WorkspaceId and alias are ASCII identities of 1..=128 bytes.
export function isWorkspaceBindingAddress(value: unknown): value is string {
  if (typeof value !== 'string') return false;
  const match = /^tofu:\/\/workspace\/[A-Za-z0-9_.-]{1,128}\/([A-Za-z0-9_.-]{1,128})\/$/.exec(value);
  return Boolean(match && match[0] === value && match[1] !== '.' && match[1] !== '..');
}

export function workspaceExecutionApprovalAddress(
  toolName: unknown, status: string, executionEffect: unknown, content: unknown,
): string | null {
  const placement = toolName === 'resource_query' && (status === 'done' || status === 'completed');
  const refused = toolName === 'run_command' && toolEffectOutcome(executionEffect, status) === 'not_started';
  if ((!placement && !refused) || typeof content !== 'string' || !content.includes(APPROVAL_CODE)) return null;
  try {
    const result = JSON.parse(content);
    if (placement && (result?.evidence !== 'authorized_resource_placement'
        || result.execution?.state !== 'approval_required' || 'run_command' in result.execution)) return null;
    const refusal = placement ? result.execution : result;
    if (refusal?.code !== APPROVAL_CODE || refusal.review_request?.operation !== 'enable_workspace_execution') return null;
    const address: unknown = refusal.review_request.workspace;
    return isWorkspaceBindingAddress(address) ? address : null;
  } catch {
    return null;
  }
}
