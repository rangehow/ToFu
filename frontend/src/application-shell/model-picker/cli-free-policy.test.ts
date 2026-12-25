import { describe, expect, it } from 'vitest';
import type { ModelRoutingDocument } from '../../api/api-v1-model-routing.generated';
import { projectExternalRuntimeCatalog, projectModelPickerCatalog } from './index';

function routingDoc(): ModelRoutingDocument {
  return {
    contract_version: 'tofu.model-routing/v2',
    creators: [
      { creator_id: 'google', name: 'Google' },
      { creator_id: 'opencode', name: 'OpenCode' },
      { creator_id: 'deepseek', name: 'DeepSeek' },
    ],
    models: [
      { creator_id: 'google', model_id: 'gemini-4-neon-high', display_name: 'Gemini 4 Neon (High)', capabilities: ['text'] },
      { creator_id: 'opencode', model_id: 'muse-ember-1.1', display_name: 'Muse Ember 1.1', capabilities: ['text'] },
      { creator_id: 'deepseek', model_id: 'deepseek-v4.1-flash', display_name: 'DeepSeek V4.1 Flash', capabilities: ['text'] },
    ],
    providers: [
      { provider_id: 'local_cli:antigravity', name: 'Antigravity (CLI)', scope: 'public', brand: 'antigravity' },
      { provider_id: 'local_cli:opencode', name: 'OpenCode (CLI)', scope: 'public', brand: 'opencode' },
      { provider_id: 'opencode_go', name: 'OpenCode Go', scope: 'public', brand: 'opencode' },
    ],
    provider_accesses: [
      { provider_access_id: 'pa_ag_cli', provider_id: 'local_cli:antigravity', enabled: true, quota_policy: {} },
      { provider_access_id: 'pa_oc_cli', provider_id: 'local_cli:opencode', enabled: true, quota_policy: {} },
      { provider_access_id: 'pa_oc_go', provider_id: 'opencode_go', enabled: true, quota_policy: {} },
    ],
    connections: [
      { connection_id: 'c_ag_cli', provider_access_id: 'pa_ag_cli', base_url: 'local-cli://antigravity', protocol: 'local_cli', enabled: true, priority: 100, extra_headers: {} },
      { connection_id: 'c_oc_cli', provider_access_id: 'pa_oc_cli', base_url: 'local-cli://opencode', protocol: 'local_cli', enabled: true, priority: 100, extra_headers: {} },
      { connection_id: 'c_oc_go', provider_access_id: 'pa_oc_go', base_url: 'https://opencode.ai/zen/go/v1', protocol: 'openai', enabled: true, priority: 100, extra_headers: {} },
    ],
    credentials: [],
    offerings: [
      // A stale/heuristic free marker on a non-OpenCode CLI must never be called free.
      { offering_id: 'off_ag_neon', provider_access_id: 'pa_ag_cli', identity_state: 'confirmed', model: { creator_id: 'google', model_id: 'gemini-4-neon-high' }, enabled: true, free_tier: true, service_tier: 'free', capabilities: ['text'] },
      // OpenCode's own explicit free channel stays free.
      { offering_id: 'off_oc_muse_free', provider_access_id: 'pa_oc_cli', identity_state: 'confirmed', model: { creator_id: 'opencode', model_id: 'muse-ember-1.1' }, enabled: true, free_tier: true, service_tier: 'free', capabilities: ['text'] },
      // A non-CLI API free offering keeps its existing free classification.
      { offering_id: 'off_go_ds_free', provider_access_id: 'pa_oc_go', identity_state: 'confirmed', model: { creator_id: 'deepseek', model_id: 'deepseek-v4.1-flash' }, enabled: true, free_tier: true, service_tier: 'free', capabilities: ['text'] },
    ],
    deployments: [
      { deployment_id: 'd_ag_neon', offering_id: 'off_ag_neon', connection_id: 'c_ag_cli', wire_model_id: 'gemini-4-neon-high', free_tier: true, service_tier: 'free', identity_confidence: 'high', probe_status: 'passed', priority: 10 },
      { deployment_id: 'd_oc_muse_free', offering_id: 'off_oc_muse_free', connection_id: 'c_oc_cli', wire_model_id: 'opencode/muse-ember-1.1-free', free_tier: true, service_tier: 'free', identity_confidence: 'high', probe_status: 'passed', priority: 10 },
      { deployment_id: 'd_go_ds_free', offering_id: 'off_go_ds_free', connection_id: 'c_oc_go', wire_model_id: 'deepseek-v4.1-flash', free_tier: true, service_tier: 'free', identity_confidence: 'high', probe_status: 'passed', priority: 10 },
    ],
  } as unknown as ModelRoutingDocument;
}

describe('CLI free classification', () => {
  it('marks only explicitly free OpenCode external runtime models as free', () => {
    const rows = projectExternalRuntimeCatalog([
      {
        runtime: 'acp', subscription: 'antigravity', label: 'Antigravity (CLI)', brand: 'antigravity',
        connected: true, availability: 'available',
        models: [{ id: 'gemini-4-neon-high', name: 'Gemini 4 Neon (High)', free: true }],
      },
      {
        runtime: 'opencode_acp', subscription: 'opencode', label: 'OpenCode (CLI)', brand: 'opencode',
        connected: true, availability: 'available',
        models: [
          { id: 'opencode/free-x', name: 'Free X', free: true },
          { id: 'opencode/paid-y', name: 'Paid Y', free: false },
          { id: 'opencode/unknown-z', name: 'Unknown Z' },
        ],
      },
      {
        // The OpenCode subscription alone is not enough: the runtime must also match.
        runtime: 'acp', subscription: 'opencode', label: 'Spoofed OpenCode', brand: 'opencode',
        connected: true, availability: 'available',
        models: [{ id: 'opencode/spoof-free', name: 'Spoof Free', free: true }],
      },
    ]);

    const neon = rows.find(row => row.model_id === 'gemini-4-neon-high')!;
    expect(neon.free_tier).toBe(false);
    expect(neon.has_free_option).toBe(false);
    expect(neon.service_tier).toBe('subscription');

    expect(rows.find(row => row.model_id === 'opencode/free-x')).toMatchObject({ free_tier: true, service_tier: 'free' });
    expect(rows.find(row => row.model_id === 'opencode/paid-y')).toMatchObject({ free_tier: false, service_tier: 'subscription' });
    expect(rows.find(row => row.model_id === 'opencode/unknown-z')).toMatchObject({ free_tier: false, service_tier: 'subscription' });
    expect(rows.find(row => row.model_id === 'opencode/spoof-free')).toMatchObject({ free_tier: false, service_tier: 'subscription' });
  });

  it('keeps non-OpenCode local CLI offerings non-free while preserving API and OpenCode free tiers', () => {
    const rows = projectModelPickerCatalog(routingDoc(), []);
    const neon = rows.find(row => row.model_id === 'gemini-4-neon-high')!;
    expect(neon.free_tier).toBe(false);
    expect(neon.has_free_option).toBe(false);
    expect(neon.service_tier).toBe('subscription');
    expect(neon.provider_options?.[0]).toMatchObject({ free_tier: false, service_tier: 'subscription' });

    const muse = rows.find(row => row.model_id === 'muse-ember-1.1')!;
    expect(muse.free_tier).toBe(true);
    expect(muse.provider_options?.[0]).toMatchObject({ free_tier: true, service_tier: 'free' });

    const deepseek = rows.find(row => row.model_id === 'deepseek-v4.1-flash')!;
    expect(deepseek.free_tier).toBe(true);
    expect(deepseek.provider_options?.[0]).toMatchObject({ free_tier: true, service_tier: 'free' });
  });
});
