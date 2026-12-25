// @vitest-environment jsdom
import {afterEach, beforeEach, describe, expect, it, vi} from 'vitest';
import type {ExternalCliEntry, ExternalClisInventory} from '../../api/endpoint-registry/oauth';
import {featureRegistry} from '../../feature-registry';
import {createLifecycleScope} from '../../lifecycle';
import type {SettingsReadSession} from './panel-read-session';
import {mountExternalCliCard, mountLocalClisHub} from './external-cli-card';

vi.mock('../../i18n', () => ({
  t: (key: string) => key,
}));

function makeSession(): SettingsReadSession {
  const scope = createLifecycleScope();
  return {
    scope,
    isCurrent: () => !scope.signal.aborted,
  } as unknown as SettingsReadSession;
}

function sampleInventory(): ExternalClisInventory {
  const clis: ExternalCliEntry[] = [
    {
      driver: 'command_code_acp',
      subscription: 'command_code',
      provider_id: 'local_cli:command_code',
      label: 'Command Code (CLI)',
      brand: 'commandcode',
      protocol: 'acp-v1',
      executable: 'cmd',
      executable_path: '/usr/local/bin/cmd',
      installed: true,
      state: 'installed_unprobed',
      has_free_or_cli_quota: true,
      supports_mode_c: true,
      install_command: 'npm i -g @commandcode/cli',
      docs_url: 'https://commandcode.ai/docs/reference/cli/models',
      models: [],
      model_count: 0,
      engineReady: true,
    },
    {
      driver: 'qwen_acp',
      subscription: 'qwen',
      provider_id: 'local_cli:qwen',
      label: 'Qwen Code (CLI)',
      brand: 'qwen',
      protocol: 'acp-v1',
      executable: 'qwen',
      executable_path: '/usr/local/bin/qwen',
      installed: true,
      state: 'ready',
      has_free_or_cli_quota: false,
      supports_mode_c: true,
      install_command: 'npm i -g @qwen-code/qwen-code',
      docs_url: 'https://github.com/QwenLM/qwen-code',
      models: [{id: 'qwen3-coder', name: 'Qwen3 Coder', free: false}],
      model_count: 1,
      engineReady: true,
    },
    {
      driver: 'kiro_acp',
      subscription: 'kiro',
      provider_id: 'local_cli:kiro',
      label: 'Kiro (CLI)',
      brand: 'kiro',
      protocol: 'acp-v1',
      executable: 'kiro-cli',
      installed: false,
      state: 'missing_cli',
      has_free_or_cli_quota: true,
      supports_mode_c: true,
      install_command: '',
      docs_url: 'https://kiro.dev/docs/cli/',
      models: [],
      model_count: 0,
      engineReady: true,
    },
    {
      driver: 'copilot_acp',
      subscription: 'copilot',
      provider_id: 'local_cli:copilot',
      label: 'GitHub Copilot (CLI)',
      brand: 'github',
      protocol: 'acp-v1',
      executable: 'copilot',
      installed: false,
      state: 'missing_cli',
      has_free_or_cli_quota: true,
      supports_mode_c: true,
      install_command: 'npm i -g @github/copilot',
      docs_url: 'https://docs.github.com/en/copilot/how-tos/use-copilot-agents/use-copilot-cli',
      models: [],
      model_count: 0,
      engineReady: true,
    },
    {
      driver: 'gemini_acp',
      subscription: 'gemini',
      provider_id: 'local_cli:gemini',
      label: 'Gemini CLI',
      brand: 'google',
      protocol: 'acp-v1',
      executable: 'gemini',
      installed: false,
      state: 'missing_cli',
      has_free_or_cli_quota: true,
      supports_mode_c: true,
      install_command: 'npm i -g @google/gemini-cli',
      docs_url: 'https://github.com/google-gemini/gemini-cli',
      models: [],
      model_count: 0,
      engineReady: true,
    },
  ];
  return {
    supported: true,
    mode_c_ready: true,
    engine_ready: true,
    clis,
  };
}

async function flushMicrotasks(): Promise<void> {
  await Promise.resolve();
  await Promise.resolve();
}

describe('external-cli-card', () => {
  const prevApi = featureRegistry.Api;
  const externalClisStatus = vi.fn();
  const externalCliProbe = vi.fn();
  const loadModelRoutingAuthority = vi.fn(async () => undefined);
  const openProviderFromSubscription = vi.fn();

  beforeEach(() => {
    document.body.innerHTML = '';
    document.documentElement.lang = 'en';
    externalClisStatus.mockReset();
    externalCliProbe.mockReset();
    loadModelRoutingAuthority.mockClear();
    openProviderFromSubscription.mockClear();
    (featureRegistry as unknown as Record<string, unknown>).Api = {
      oauth: {
        externalClisStatus,
        externalCliProbe,
      },
    };
    (featureRegistry as unknown as Record<string, unknown>)._loadModelRoutingAuthority =
      loadModelRoutingAuthority;
    (featureRegistry as unknown as Record<string, unknown>)._openProviderFromSubscription =
      openProviderFromSubscription;
  });

  afterEach(() => {
    (featureRegistry as unknown as Record<string, unknown>).Api = prevApi;
    delete (featureRegistry as unknown as Record<string, unknown>)._loadModelRoutingAuthority;
    delete (featureRegistry as unknown as Record<string, unknown>)._openProviderFromSubscription;
  });

  it('loads zero-spawn status, probes on click, emits tofu:ext-models, and opens model routing', async () => {
    externalClisStatus.mockResolvedValue(sampleInventory());
    externalCliProbe.mockResolvedValue({
      ...sampleInventory().clis[0],
      state: 'ready',
      models: [{id: 'glm-5', name: 'GLM-5', free: false}],
      model_count: 1,
      synced: true,
    });

    const host = document.createElement('section');
    document.body.append(host);
    const session = makeSession();
    const extEvents: CustomEvent[] = [];
    const onExt = (ev: Event) => { extEvents.push(ev as CustomEvent); };
    window.addEventListener('tofu:ext-models', onExt);

    const scope = mountExternalCliCard(host, session, {
      subscription: 'command_code',
      driver: 'command_code_acp',
      title: 'Command Code (CLI)',
      brand: 'commandcode',
    });
    await flushMicrotasks();

    expect(externalClisStatus).toHaveBeenCalledTimes(1);
    expect(externalCliProbe).not.toHaveBeenCalled();
    expect(host.textContent).toContain('Command Code (CLI)');
    expect(host.textContent).toContain('acp-v1');
    expect(host.textContent).toContain('Installed (unprobed)');

    const buttons = [...host.querySelectorAll('button')];
    const probeBtn = buttons.find(b => b.textContent?.includes('Probe & Sync Catalog'))!;
    expect(probeBtn).toBeTruthy();
    probeBtn.click();
    await flushMicrotasks();

    expect(externalCliProbe).toHaveBeenCalledWith(
      'command_code_acp',
      expect.objectContaining({refresh: true}),
    );
    expect(host.textContent).toContain('Ready');
    expect(host.textContent).toContain('1 cached model(s)');
    expect(host.textContent).toContain('Mode C');
    expect(extEvents).toHaveLength(1);
    expect(extEvents[0].detail.runtime).toBe('command_code_acp');
    expect(extEvents[0].detail.subscription).toBe('command_code');
    expect(loadModelRoutingAuthority).toHaveBeenCalledWith(true);

    const manageBtn = buttons.find(b => b.textContent === 'settings.oauthManageCliModels')!;
    expect(manageBtn.hidden).toBe(false);
    manageBtn.click();
    expect(openProviderFromSubscription).toHaveBeenCalledWith('local_cli:command_code');

    window.removeEventListener('tofu:ext-models', onExt);
    scope.destroy();
    session.scope.destroy();
  });

  it('never labels non-OpenCode CLI models as free, while allowing OpenCode explicit free models', async () => {
    document.documentElement.lang = 'zh';
    const inventory = sampleInventory();
    inventory.clis[1] = {
      ...inventory.clis[1],
      state: 'ready',
      models: [{id: 'qwen3-coder', name: 'Qwen3 Coder', free: true}],
      model_count: 1,
    };
    externalClisStatus.mockResolvedValue(inventory);

    const host = document.createElement('section');
    document.body.append(host);
    const session = makeSession();
    const scope = mountLocalClisHub(host, session);
    await flushMicrotasks();
    expect(host.textContent).not.toContain('免费');
    scope.destroy();
    session.scope.destroy();

    document.documentElement.lang = 'en';
    const opencodeEntry: ExternalCliEntry = {
      driver: 'opencode_acp',
      subscription: 'opencode',
      provider_id: 'local_cli:opencode',
      label: 'OpenCode (CLI)',
      brand: 'opencode',
      protocol: 'acp-v1',
      executable: 'opencode',
      executable_path: '/usr/local/bin/opencode',
      installed: true,
      state: 'ready',
      has_free_or_cli_quota: true,
      supports_mode_c: true,
      install_command: '',
      docs_url: '',
      models: [
        {id: 'opencode/free-x', name: 'Free X', free: true},
        {id: 'opencode/paid-y', name: 'Paid Y', free: false},
      ],
      model_count: 2,
      engineReady: true,
    };
    externalClisStatus.mockResolvedValue({...inventory, clis: [...inventory.clis, opencodeEntry]});
    const opencodeHost = document.createElement('section');
    document.body.append(opencodeHost);
    const opencodeSession = makeSession();
    const opencodeScope = mountExternalCliCard(opencodeHost, opencodeSession, {
      subscription: 'opencode',
      driver: 'opencode_acp',
      title: 'OpenCode (CLI)',
      brand: 'opencode',
    });
    await flushMicrotasks();
    expect(opencodeHost.textContent).toContain('2 cached model(s)');
    expect(opencodeHost.textContent).toContain('(1 free)');
    opencodeScope.destroy();
    opencodeSession.scope.destroy();
  });

  it('mounts Local Coding CLIs Hub with all 4 standalone ACP CLIs and read-only install commands', async () => {
    externalClisStatus.mockResolvedValue(sampleInventory());

    const host = document.createElement('section');
    document.body.append(host);
    const session = makeSession();
    const scope = mountLocalClisHub(host, session);
    await flushMicrotasks();

    expect(host.hidden).toBe(false);
    const cards = [...host.querySelectorAll<HTMLElement>('[data-external-cli-subscription]')];
    expect(cards.map(c => c.dataset.externalCliSubscription)).toEqual([
      'qwen', 'kiro', 'copilot', 'gemini',
    ]);
    // Missing CLI shows copyable official install command without executing anything.
    const geminiCard = cards.find(c => c.dataset.externalCliSubscription === 'gemini')!;
    const installInput = geminiCard.querySelector<HTMLInputElement>('input[readonly]')!;
    expect(installInput.value).toBe('npm i -g @google/gemini-cli');
    expect(externalCliProbe).not.toHaveBeenCalled();

    scope.destroy();
    expect(host.hidden).toBe(true);
    session.scope.destroy();
  });
});
