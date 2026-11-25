// @vitest-environment jsdom
import { afterEach, describe, expect, it } from 'vitest';
import type { ModelRoutingDocument } from '../../api/api-v1-model-routing.generated';
import { featureRegistry } from '../../feature-registry';
import { connectedModels } from './subscription-plans';

const registry = featureRegistry as unknown as {_stgModelRouting?: ModelRoutingDocument | null};

function offering(modelId: string | null, {confirmed = true}: {confirmed?: boolean} = {}) {
  const model = modelId && confirmed ? {creator_id: 'deepseek', model_id: modelId} : undefined;
  return {
    offering_id: `off-${modelId ?? 'pending'}`,
    provider_access_id: 'access-oc',
    identity_state: confirmed ? 'confirmed' : 'pending_identity',
    model,
    pending_model_id: confirmed ? undefined : modelId ?? 'unresolved-wire',
    enabled: true,
    capabilities: ['text'],
    context_window: 1_000_000,
    priority: 0,
  };
}

function document(offerings: ReturnType<typeof offering>[]): ModelRoutingDocument {
  return {
    contract_version: 'tofu.model-routing/v2',
    revision: 1,
    providers: [{provider_id: 'opencode_go', name: 'OpenCode Go', scope: 'public'}],
    provider_accesses: [{provider_access_id: 'access-oc', provider_id: 'opencode_go', enabled: true}],
    offerings,
  } as unknown as ModelRoutingDocument;
}

afterEach(() => { registry._stgModelRouting = null; });

describe('subscription plan card model count', () => {
  it('matches the provider card projection: identified models only', () => {
    registry._stgModelRouting = document([
      offering('deepseek-v4.1-flash'),
      offering('glm-5.3'),
      offering('text-embedding-3-small', {confirmed: false}),
      offering('beam-free', {confirmed: false}),
    ]);
    expect(connectedModels('opencode_go')).toBe(2);
  });

  it('counts one model once when several offerings serve it', () => {
    registry._stgModelRouting = document([
      offering('deepseek-v4.1-flash'),
      offering('deepseek-v4.1-flash'),
    ]);
    expect(connectedModels('opencode_go')).toBe(1);
  });

  it('is signed out only when the provider is absent', () => {
    registry._stgModelRouting = document([]);
    expect(connectedModels('other_plan')).toBeNull();
  });
});