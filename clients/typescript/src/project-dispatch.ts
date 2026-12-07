/**
 * Project dispatch DAG API: topology board, redline resolution, optimistic
 * memo rework and directive revocation.
 *
 * Wire authority: `contracts/api_v4.yaml` + the generated DTOs/paths in
 * `api-v4.generated.ts`. The server owns the bounded head CAS; the SDK only
 * sends the owner's intent and validates the projection it gets back.
 */
import type { Tofu } from './client.js';
import {
  PROJECT_TOPOLOGY_BOARD_PATH,
  parseProjectTopologyBoard,
  parseResolveDecisionResult,
  parseReworkMemoResult,
  parseRevokeDirectiveResult,
  projectDecisionResolvePath,
  projectDirectiveRevokePath,
  projectMemoReworkPath,
  type ProjectTopologyBoard,
  type ResolveDecisionResult,
  type ReworkMemoResult,
  type RevokeDirectiveResult,
} from './project-dispatch-contract.js';

// `FetchTransport.responseBody` already unwraps the v4 envelope and restores
// the `ok` discriminator, so these parsers receive the domain projection.

export class ProjectDispatchAPI {
  constructor(private c: Tofu) {}

  topologyBoard(projectPath: string): Promise<ProjectTopologyBoard> {
    const query = new URLSearchParams({ project_path: projectPath });
    return this.c
      ._json('GET', `${PROJECT_TOPOLOGY_BOARD_PATH}?${query}`)
      .then((data) => parseProjectTopologyBoard(data));
  }

  resolveDecision(
    projectPath: string,
    decisionId: string,
    chosenOptionId: string,
  ): Promise<ResolveDecisionResult> {
    const query = new URLSearchParams({ project_path: projectPath });
    return this.c
      ._json('POST', `${projectDecisionResolvePath(decisionId)}?${query}`, {
        json: { chosenOptionId },
      })
      .then((data) => parseResolveDecisionResult(data));
  }

  reworkMemo(
    projectPath: string,
    memoId: string,
    chosenOptionId: string,
    sourceRouterConvId?: string,
  ): Promise<ReworkMemoResult> {
    const query = new URLSearchParams({ project_path: projectPath });
    const json: Record<string, unknown> = { chosenOptionId };
    if (sourceRouterConvId) json.sourceRouterConvId = sourceRouterConvId;
    return this.c
      ._json('POST', `${projectMemoReworkPath(memoId)}?${query}`, { json })
      .then((data) => parseReworkMemoResult(data));
  }

  revokeDirective(
    projectPath: string,
    directiveId: string,
    reason: string,
  ): Promise<RevokeDirectiveResult> {
    const query = new URLSearchParams({ project_path: projectPath });
    return this.c
      ._json('POST', `${projectDirectiveRevokePath(directiveId)}?${query}`, {
        json: { reason },
      })
      .then((data) => parseRevokeDirectiveResult(data));
  }
}
