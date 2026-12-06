/** Read reviewed resource intents from Home tool results and delegated clicks. */
import { toolEffectOutcome } from './tool-effect-presentation';
import type { CommandAccessPrerequisiteRequest, CommandAccessReviewRequest, WorkspaceMoveRecheck, WorkspaceMoveReviewRequest } from '../../features/devices/model';

type AccessReviewRequest = CommandAccessPrerequisiteRequest | CommandAccessReviewRequest;
export type ToolResourceReviewRequest = AccessReviewRequest | WorkspaceMoveReviewRequest;

interface WorkspaceMovePresentation {
  workspace: string;
  source: string;
  destination: string;
  request?: WorkspaceMoveReviewRequest;
  recheck?: WorkspaceMoveRecheck;
}
export type { ResourceReviewOrigin } from '../../features/devices/model';

type ReviewLabel = 'tool.workspaceExecutionApprovalRequired'
  | 'tool.publicWebShareApprovalRequired' | 'tool.publicWebAudienceApprovalRequired'
  | 'tool.namedServiceShareApprovalRequired' | 'tool.namedServiceConsumerApprovalRequired';
type NamedOfferRequest = Extract<CommandAccessPrerequisiteRequest, { operation: 'share_named_service' }>;
type NamedOfferChoice = { endpoint: string; request: NamedOfferRequest };
type ScopeChoice = { label: 'tool.shareRequestedPages' | 'tool.shareEntireSite'; request: AccessReviewRequest };
type ToolResourceReview =
  | { request: CommandAccessPrerequisiteRequest; label: ReviewLabel }
  | ({ address: string; label: ReviewLabel } & (
    { choices: NamedOfferChoice[]; prompt: 'tool.chooseNamedServiceEndpoint' }
    | { choices: ScopeChoice[]; prompt: 'tool.choosePublicWebScope' }
  ));

function isWorkspaceBindingAddress(value: unknown): value is string {
  if (typeof value !== 'string') return false;
  const match = /^tofu:\/\/workspace\/[A-Za-z0-9_.-]{1,128}\/([A-Za-z0-9_.-]{1,128})\/$/.exec(value);
  return Boolean(match && match[0] === value && match[1] !== '.' && match[1] !== '..');
}

function isPublicPageAddress(value: unknown): value is string {
  if (typeof value !== 'string' || /[?#\\\x00-\x20\x7f]/u.test(value)) return false;
  try {
    const url = new URL(value);
    return url.href === value && (url.protocol === 'https:' || url.protocol === 'http:')
      && !url.username && !url.password;
  } catch {
    return false;
  }
}

function isNamedServiceAddress(value: unknown): value is string {
  return typeof value === 'string' && /^tofu:\/\/service\/[A-Za-z0-9_.-]{1,128}$/u.exec(value)?.[0] === value
    && !['.', '..'].includes(value.slice('tofu://service/'.length));
}

function reviewRequest(value: unknown): CommandAccessPrerequisiteRequest | null {
  if (!value || typeof value !== 'object') return null;
  const request = value as Record<string, unknown>;
  if (request.operation === 'enable_workspace_execution' && isWorkspaceBindingAddress(request.workspace)) {
    return { operation: request.operation, workspace: request.workspace };
  }
  if (request.operation === 'share_named_service' && isNamedServiceAddress(request.service_id)
      && (request.paired_nodes === undefined || request.paired_nodes === true)
      && (request.offer_digest === undefined || (typeof request.offer_digest === 'string'
        && request.offer_digest.length === 64 && /^[a-f0-9]{64}$/u.test(request.offer_digest)))) {
    return { operation: request.operation, service_id: request.service_id,
      ...(typeof request.offer_digest === 'string' ? { offer_digest: request.offer_digest } : {}),
      ...(request.paired_nodes ? { paired_nodes: true } : {}) };
  }
  if (request.operation === 'extend_named_service_access' && isNamedServiceAddress(request.service_id)
      && typeof request.consumer === 'string' && request.consumer !== 'home'
      && /^[A-Za-z0-9_.-]{1,128}$/u.exec(request.consumer)?.[0] === request.consumer
      && !['.', '..'].includes(request.consumer)
      && typeof request.grant === 'string' && request.grant.length === 64 && /^[a-f0-9]{64}$/u.test(request.grant)) {
    return { operation: request.operation, service_id: request.service_id,
      consumer: request.consumer, grant: request.grant };
  }
  if (request.operation === 'share_public_page' && isPublicPageAddress(request.endpoint)
      && request.follow_delegated_providers === true
      && (request.paired_nodes === undefined || request.paired_nodes === true)) {
    return { operation: request.operation, endpoint: request.endpoint, follow_delegated_providers: true,
      ...(request.paired_nodes ? { paired_nodes: true } : {}) };
  }
  if (request.operation === 'set_public_web_audience' && isPublicPageAddress(request.endpoint)
      && (request.scope === 'page' || request.scope === 'site') && request.paired_nodes === true) {
    return { operation: request.operation, endpoint: request.endpoint, scope: request.scope, paired_nodes: true };
  }
  if (request.operation === 'share_public_page_from_site' && isPublicPageAddress(request.endpoint)
      && (request.follow_delegated_providers === undefined || request.follow_delegated_providers === true)
      && Object.keys(request).every(key => ['operation', 'endpoint', 'follow_delegated_providers'].includes(key))) {
    return { operation: request.operation, endpoint: request.endpoint,
      ...(request.follow_delegated_providers ? { follow_delegated_providers: true } : {}) };
  }
  return null;
}

function isResourceIdentity(id: unknown): id is string {
  return typeof id === 'string'
    && /^[A-Za-z0-9_.-]{1,128}$/u.exec(id)?.[0] === id && id !== '.' && id !== '..';
}

export function parseWorkspaceMoveReviewRequest(value: unknown): WorkspaceMoveReviewRequest | null {
  if (!value || typeof value !== 'object') return null;
  const { operation, selection } = value as Record<string, unknown>;
  if (operation !== 'move_workspace' || !selection || typeof selection !== 'object') return null;
  const { workspace, destination_node, destination_directory, placement_digest, workspace_exec } =
    selection as Record<string, unknown>;
  if (!isWorkspaceBindingAddress(workspace) || !isResourceIdentity(destination_node) || !isResourceIdentity(destination_directory)
      || typeof placement_digest !== 'string' || !/^[a-f0-9]{64}$/u.test(placement_digest)
      || placement_digest.length !== 64 || (workspace_exec !== undefined && workspace_exec !== true)
      || Object.keys(selection).length !== (workspace_exec ? 5 : 4) || Object.keys(value).length !== 2) return null;
  return { operation, selection: {
    workspace, destination_node, destination_directory, placement_digest,
    ...(workspace_exec ? { workspace_exec: true } : {}),
  } };
}

export function parseWorkspaceMoveRecheck(value: unknown): WorkspaceMoveRecheck | null {
  if (!value || typeof value !== 'object') return null;
  const fields = new Set(['workspace_move', 'runtimes', 'services']);
  if (!Object.keys(value).every(key => fields.has(key))) return null;
  const { workspace_move, runtimes, services } = value as Record<string, unknown>;
  const move = parseWorkspaceMoveReviewRequest({ operation: 'move_workspace', selection: workspace_move });
  if (!move) return null;
  const recheck: WorkspaceMoveRecheck = { workspace_move: move.selection };
  if (runtimes !== undefined) {
    if (!Array.isArray(runtimes) || !runtimes.every(runtime => typeof runtime === 'string')) return null;
    recheck.runtimes = runtimes;
  }
  if (services !== undefined) {
    if (!services || typeof services !== 'object' || Array.isArray(services)) return null;
    const entries = Object.entries(services);
    if (!entries.every(([name, address]) => /^[A-Za-z_][A-Za-z0-9_]*$/u.test(name)
      && (isNamedServiceAddress(address) || isPublicPageAddress(address)))) return null;
    recheck.services = Object.fromEntries(entries);
  }
  return recheck;
}

export function parseToolResourceReviewRequest(encoded: string | undefined): ToolResourceReviewRequest | null {
  if (!encoded) return null;
  try {
    const value = JSON.parse(encoded);
    if (value?.operation === 'approve_command_access') {
      if (!Array.isArray(value.changes) || value.changes.length < 2) return null;
      const changes = value.changes.map(reviewRequest);
      if (!changes.every((request: CommandAccessPrerequisiteRequest | null) => request !== null)) return null;
      return { operation: 'approve_command_access', changes };
    }
    return parseWorkspaceMoveReviewRequest(value) ?? reviewRequest(value);
  } catch {
    return null;
  }
}

function namedOfferChoices(network: Record<string, unknown>): ToolResourceReview | null {
  if (!isNamedServiceAddress(network.target) || typeof network.consumer !== 'string' || !network.consumer
      || 'review_request' in network || !Array.isArray(network.offer_choices)) return null;
  const choices: NamedOfferChoice[] = [];
  const endpoints = new Set<string>();
  const digests = new Set<string>();
  for (const choice of network.offer_choices) {
    const request = reviewRequest(choice?.review_request);
    const endpoint = choice?.endpoint;
    if (request?.operation !== 'share_named_service' || !request.offer_digest || request.service_id !== network.target
        || (network.consumer !== 'home') !== (request.paired_nodes === true) || typeof endpoint !== 'string'
        || (!isPublicPageAddress(endpoint) && !/^tcp:\/\/[^/?#@\s]+:[0-9]+$/u.test(endpoint))
        || endpoints.has(endpoint) || digests.has(request.offer_digest)) return null;
    endpoints.add(endpoint);
    digests.add(request.offer_digest);
    choices.push({ endpoint, request });
  }
  return choices.length > 1 ? { choices, address: network.target, label: 'tool.namedServiceShareApprovalRequired',
    prompt: 'tool.chooseNamedServiceEndpoint' } : null;
}

function siteAccessChoices(network: Record<string, unknown>): ToolResourceReview | null {
  if (!isPublicPageAddress(network.target) || typeof network.consumer !== 'string' || !network.consumer
      || network.consumer === 'home' || 'review_request' in network) return null;
  const origin = new URL(network.target).origin;
  if (network.target !== origin + '/') return null;
  const offered = network.review_choices as { pages?: unknown; site?: unknown } | null;
  const site = reviewRequest(offered?.site);
  if (site?.operation !== 'set_public_web_audience' || site.scope !== 'site'
      || site.endpoint !== network.target || !Array.isArray(offered?.pages)) return null;
  const pages: CommandAccessPrerequisiteRequest[] = [];
  const seen = new Set<string>();
  for (const raw of offered.pages) {
    const page = reviewRequest(raw);
    if (page?.operation !== 'share_public_page_from_site' || new URL(page.endpoint).origin !== origin
        || seen.has(page.endpoint)) return null;
    seen.add(page.endpoint);
    pages.push(page);
  }
  if (pages.length < 2) return null;
  return {
    address: network.target,
    label: 'tool.publicWebAudienceApprovalRequired',
    prompt: 'tool.choosePublicWebScope',
    choices: [
      { label: 'tool.shareRequestedPages', request: { operation: 'approve_command_access', changes: pages } },
      { label: 'tool.shareEntireSite', request: site },
    ],
  };
}

export function resolveToolResourceOfferReview(
  encoded: string | undefined, selections: string[],
): ToolResourceReviewRequest | null {
  if (!encoded) return null;
  try {
    const plan: unknown = JSON.parse(encoded);
    if (!Array.isArray(plan)) return null;
    let selected = 0;
    const changes: CommandAccessPrerequisiteRequest[] = [];
    for (const entry of plan) {
      const request = entry === null
        ? parseToolResourceReviewRequest(selections[selected++])
        : reviewRequest(entry);
      if (!request || request.operation === 'move_workspace') return null;
      if (request.operation === 'approve_command_access') {
        if (!request.changes.every(change => change.operation === 'share_public_page_from_site')) return null;
        changes.push(...request.changes);
      } else {
        if (entry === null && !(
          (request.operation === 'share_named_service' && request.offer_digest)
          || (request.operation === 'set_public_web_audience' && request.scope === 'site')
        )) return null;
        changes.push(request);
      }
    }
    if (selected !== selections.length || changes.length === 0) return null;
    return changes.length === 1 ? changes[0] : { operation: 'approve_command_access', changes };
  } catch {
    return null;
  }
}

export function parseNetworkResourceReview(value: unknown): ToolResourceReview | null {
  if (!value || typeof value !== 'object') return null;
  const network = value as Record<string, unknown>;
  if (network.state !== 'approval_required' || 'provider' in network) return null;
  if (network.reason === 'service_offer_choice_required') return namedOfferChoices(network);
  if (network.reason === 'site_access_choice_required') return siteAccessChoices(network);
  const request = reviewRequest(network.review_request);
  if (request?.operation === 'extend_named_service_access') {
    if (network.reason !== 'consumer_access_missing' || network.target !== request.service_id
        || network.consumer !== request.consumer) return null;
    return { request, label: 'tool.namedServiceConsumerApprovalRequired' };
  }
  if (request?.operation === 'share_named_service') {
    if (network.reason !== 'share_missing' || network.target !== request.service_id
        || typeof network.consumer !== 'string' || !network.consumer
        || (network.consumer !== 'home') !== (request.paired_nodes === true)) return null;
    return { request, label: 'tool.namedServiceShareApprovalRequired' };
  }
  if (request?.operation === 'set_public_web_audience' || request?.operation === 'share_public_page_from_site') {
    if ((request.operation === 'set_public_web_audience' && request.scope !== 'page')
        || network.reason !== 'paired_audience_missing' || network.target !== request.endpoint
        || typeof network.consumer !== 'string' || !network.consumer || network.consumer === 'home') return null;
    return { request, label: 'tool.publicWebAudienceApprovalRequired' };
  }
  if (request?.operation !== 'share_public_page' || request.endpoint !== network.target) return null;
  if (network.reason === 'share_missing') return { request, label: 'tool.publicWebShareApprovalRequired' };
  if (network.reason === 'paired_audience_missing' && request.paired_nodes === true) {
    return { request, label: 'tool.publicWebAudienceApprovalRequired' };
  }
  return null;
}

export function toolResourceReviewPresentation(
  toolName: unknown, status: string, executionEffect: unknown, content: unknown,
): { reviews: ToolResourceReview[]; resultText?: string; move?: WorkspaceMovePresentation } {
  const placement = toolName === 'resource_query' && (status === 'done' || status === 'completed');
  const effect = toolEffectOutcome(executionEffect, status);
  const refused = toolName === 'run_command' && effect === 'not_started';
  const webRead = (toolName === 'web_fetch' || toolName === 'fetch_url' || toolName === 'download_file')
    && (status === 'done' || status === 'completed' || status === 'error') && effect === null;
  if ((!placement && !refused && !webRead) || typeof content !== 'string' || !content.includes('review_request')) {
    return { reviews: [] };
  }
  try {
    const result = JSON.parse(content);
    const reviews = new Map<string, ToolResourceReview>();
    const add = (review: ToolResourceReview | null) => {
      if (!review) return;
      if ('choices' in review && review.prompt === 'tool.choosePublicWebScope') {
        for (const { request } of review.choices) {
          if (request.operation === 'approve_command_access') {
            for (const page of request.changes) reviews.delete(JSON.stringify(page));
          }
        }
      }
      reviews.set('request' in review ? JSON.stringify(review.request) : review.address, review);
    };
    if (placement && result?.evidence === 'proposed_workspace_move') {
      const preview = result.workspace_move;
      if (!isWorkspaceBindingAddress(preview?.address) || !isResourceIdentity(preview.destination?.node)
          || typeof preview.workspace_name !== 'string' || !preview.workspace_name.trim()
          || typeof preview.source?.name !== 'string' || !preview.source.name.trim()
          || typeof preview.destination.name !== 'string' || !preview.destination.name.trim()) return { reviews: [] };
      const networkPending = preview.state === 'network_approval_required';
      const request = parseWorkspaceMoveReviewRequest(preview.review_request);
      if (networkPending) {
        if ('review_request' in preview || !isResourceIdentity(preview.source.node)
            || preview.source.node === preview.destination.node) return { reviews: [] };
      } else if (!request || request.selection.workspace !== preview.address
          || request.selection.destination_node !== preview.destination.node) return { reviews: [] };
      if (preview.network?.state === 'approval_required' && Array.isArray(preview.network.service_reviews)) {
        for (const item of preview.network.service_reviews) {
          if (item?.consumer === preview.destination.node) add(parseNetworkResourceReview(item));
        }
      }
      if (networkPending && !reviews.size) return { reviews: [] };
      const recheck = reviews.size ? parseWorkspaceMoveRecheck(preview.recheck) : null;
      const canRecheck = recheck && recheck.workspace_move.workspace === preview.address
        && recheck.workspace_move.destination_node === preview.destination.node;
      return {
        reviews: [...reviews.values()],
        move: {
          workspace: preview.workspace_name, source: preview.source.name,
          destination: preview.destination.name, request: request ?? undefined,
          ...(canRecheck ? { recheck } : {}),
        },
      };
    }
    if (placement && result?.evidence !== 'authorized_resource_placement') return { reviews: [] };
    const execution = placement ? result.execution : result;
    if (placement && execution && typeof execution === 'object' && 'run_command' in execution) return { reviews: [] };
    if (webRead) {
      const includesNamedServices = result?.code === 'web_read_approval_required';
      if ((!includesNamedServices && result?.code !== 'public_web_approval_required') || result.state !== 'approval_required'
          || typeof result.output !== 'string' || !Array.isArray(result.service_reviews)) return { reviews: [] };
      for (const item of result.service_reviews) {
        if (item?.consumer !== 'home') continue;
        const review = parseNetworkResourceReview(item);
        if (!review) continue;
        if ('choices' in review) {
          if (includesNamedServices && review.choices.every(choice => 'endpoint' in choice && isPublicPageAddress(choice.endpoint))) add(review);
        } else if (
          (review.request.operation === 'share_public_page'
            || (includesNamedServices && review.request.operation === 'share_named_service' && review.request.offer_digest))
          && !review.request.paired_nodes
        ) {
          add(review);
        }
      }
      return reviews.size ? { reviews: [...reviews.values()], resultText: result.output } : { reviews: [] };
    }
    if (execution?.code === 'workspace_execution_approval_required'
        && (!placement || execution.state === 'approval_required')) {
      const request = reviewRequest(execution.review_request);
      if (request?.operation === 'enable_workspace_execution') {
        add({ request, label: 'tool.workspaceExecutionApprovalRequired' });
      }
    }
    if (placement) add(parseNetworkResourceReview(result.network));
    const reviewRefusal = refused && (execution?.code === 'workspace_execution_approval_required'
      || execution?.code === 'command_service_approval_required');
    if ((placement || reviewRefusal) && execution?.state === 'approval_required' && Array.isArray(execution.service_reviews)) {
      for (const item of execution.service_reviews) add(parseNetworkResourceReview(item));
    }
    return { reviews: [...reviews.values()] };
  } catch {
    return { reviews: [] };
  }
}
