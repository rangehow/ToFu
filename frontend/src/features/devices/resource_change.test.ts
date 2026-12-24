// @vitest-environment jsdom
import { afterEach, beforeAll, expect, it, vi } from 'vitest';
import { t } from '../../i18n';
import type { DevicesStore } from './live';
import type { ResourceChange } from './model';
import { openResourceChange } from './resource_change';

beforeAll(() => {
  HTMLDialogElement.prototype.showModal = function () { this.open = true; };
  HTMLDialogElement.prototype.close = function () {
    if (!this.open) return;
    this.open = false;
    this.dispatchEvent(new Event('close'));
  };
});

afterEach(() => { document.body.replaceChildren(); });

it('reviews a stored resource change before confirming and refreshes its applied receipt', async () => {
  const draft: ResourceChange = {
    id: 'rch-89de0c582e98346842ce7cc0e69f9d66', state: 'awaiting_confirmation',
    base_revision: 4, revision: null, can_confirm: true,
    preview: { resource_id: 'service-metrics',
      intent: { operation: 'register_service', name: 'Metrics', endpoint: 'https://metrics.example.test/v1' } },
  };
  const confirm = vi.fn().mockResolvedValue({ ...draft, state: 'applied', revision: 5 });
  const refresh = vi.fn().mockResolvedValue(undefined);
  const store = { client: { resourceChange: vi.fn().mockResolvedValue(draft), confirmResourceChange: confirm }, refresh };
  const close = openResourceChange(store as unknown as DevicesStore, draft.id, vi.fn());
  try {
    await vi.waitFor(() => expect(document.querySelector('dialog')?.textContent).toContain('https://metrics.example.test/v1'));
    expect(confirm).not.toHaveBeenCalled();
    const button = [...document.querySelectorAll('dialog button')]
      .find(node => node.textContent === t('devicesPage.wizard.confirm')) as HTMLButtonElement;
    expect(button).toBeDefined();
    button.click();
    await vi.waitFor(() => expect(document.querySelector('dialog')?.textContent).toContain(t('devicesPage.change.applied')));
    expect(confirm).toHaveBeenCalledExactlyOnceWith(draft.id);
    expect(refresh).toHaveBeenCalledOnce();
  } finally {
    close();
  }
});

it('shows the logical address, exact HTTP endpoint and paired audience before approval', async () => {
  const draft: ResourceChange = {
    id: 'rch-89de0c582e98346842ce7cc0e69f9d66', state: 'awaiting_confirmation',
    base_revision: 4, revision: null, can_confirm: true,
    preview: {
      address: 'tofu://service/builds',
      intent: {
        operation: 'share_http_service', service_id: 'builds',
        endpoint: 'http://localhost:8080/artifacts/latest', paired_nodes: true,
      },
    },
  };
  const confirm = vi.fn();
  const client = { resourceChange: vi.fn().mockResolvedValue(draft), confirmResourceChange: confirm };
  const close = openResourceChange({ client } as unknown as DevicesStore, draft.id, vi.fn());
  try {
    await vi.waitFor(() => expect(document.body.textContent).toContain('tofu://service/builds'));
    expect(document.body.textContent).toContain('http://localhost:8080/artifacts/latest');
    expect(document.body.textContent).toContain(t('devicesPage.change.shareWithPairedNodes'));
    expect(confirm).not.toHaveBeenCalled();
  } finally {
    close();
  }
});

it.each([
  ['site', true, 'devicesPage.change.publicSiteUrl', 'devicesPage.change.shareWithPairedNodes'],
  ['page', false, 'devicesPage.change.publicPageUrl', 'devicesPage.change.limitWebToHomeReview'],
] as const)('shows the exact %s and selected audience before approval', async (scope, paired, label, summary) => {
  const endpoint = scope === 'site' ? 'https://docs.example.test/' : 'https://docs.example.test/guide';
  const draft: ResourceChange = {
    id: 'rch-' + 'a'.repeat(32), state: 'awaiting_confirmation', base_revision: 3,
    revision: null, can_confirm: true,
    preview: { intent: { operation: 'set_public_web_audience', scope, endpoint, paired_nodes: paired } },
  };
  const confirm = vi.fn().mockResolvedValue({ ...draft, state: 'applied', revision: 4 });
  const store = { client: { confirmResourceChange: confirm }, refresh: vi.fn() } as unknown as DevicesStore;
  const close = openResourceChange(store, draft.id, vi.fn(), undefined, draft);
  try {
    const dialog = document.querySelector('dialog[open]')!;
    expect(dialog.textContent).toContain(t(label));
    expect(dialog.textContent).toContain(endpoint);
    expect(dialog.textContent).toContain(t(summary));
    expect(confirm).not.toHaveBeenCalled();
    [...dialog.querySelectorAll('button')].find(button => button.textContent === t('devicesPage.wizard.confirm'))!.click();
    await vi.waitFor(() => expect(confirm).toHaveBeenCalledExactlyOnceWith(draft.id));
  } finally {
    close();
  }
});

it('shows both providers and the stable address before switching a paired service', async () => {
  const draft: ResourceChange = {
    id: 'rch-89de0c582e98346842ce7cc0e69f9d66', state: 'awaiting_confirmation',
    base_revision: 4, revision: null, can_confirm: true,
    preview: { address: 'tofu://service/builds', intent: {
      operation: 'move_named_service', service_id: 'builds',
      sources: [['build-old', 'tcp://127.0.0.1:5001']],
      destination: 'New Builder', destination_node: 'build-next', endpoint: 'tcp://127.0.0.1:5002',
    } },
  };
  const confirm = vi.fn().mockResolvedValue({ ...draft, state: 'applied', revision: 5 });
  const client = { resourceChange: vi.fn().mockResolvedValue(draft), confirmResourceChange: confirm };
  const close = openResourceChange({ client, refresh: vi.fn() } as unknown as DevicesStore, draft.id, vi.fn());
  try {
    await vi.waitFor(() => expect(document.body.textContent).toContain('tofu://service/builds'));
    expect(document.body.textContent).toContain('build-old · tcp://127.0.0.1:5001');
    expect(document.body.textContent).toContain('New Builder · tcp://127.0.0.1:5002');
    expect(confirm).not.toHaveBeenCalled();
    const button = [...document.querySelectorAll<HTMLButtonElement>('dialog button')]
      .find(node => node.textContent === t('devicesPage.wizard.confirm'))!;
    button.click();
    await vi.waitFor(() => expect(confirm).toHaveBeenCalledExactlyOnceWith(draft.id));
  } finally {
    close();
  }
});

it.each([
  { label: 'an existing paired-node review', audience: undefined, home: false, paired: true },
  { label: 'a Home-only review', audience: 'home_commands', home: true, paired: false },
  { label: 'a combined review', audience: 'home_and_paired_nodes', home: true, paired: true },
] as const)('shows the TCP audience for $label before confirmation', async ({ audience, home, paired }) => {
  const draft: ResourceChange = {
    id: 'rch-89de0c582e98346842ce7cc0e69f9d66', state: 'awaiting_confirmation',
    base_revision: 4, revision: null, can_confirm: true,
    preview: {
      address: 'tofu://service/builds',
      intent: {
        operation: 'share_tcp_service', service_id: 'builds', endpoint: 'tcp://builds.internal:5432',
        ...(audience ? { audience } : {}),
      },
    },
  };
  const confirm = vi.fn();
  const client = { resourceChange: vi.fn().mockResolvedValue(draft), confirmResourceChange: confirm };
  const close = openResourceChange({ client } as unknown as DevicesStore, draft.id, vi.fn());
  try {
    await vi.waitFor(() => expect(document.body.textContent).toContain('tofu://service/builds'));
    expect(document.body.textContent).toContain('tcp://builds.internal:5432');
    expect(document.body.textContent?.includes(t('devicesPage.change.shareTcpServiceReview'))).toBe(paired);
    expect(document.body.textContent?.includes(t('devicesPage.change.shareTcpHomeReview'))).toBe(home);
    expect(confirm).not.toHaveBeenCalled();
  } finally {
    close();
  }
});

it('checks whether Colab can reuse a runtime and requires a click to submit paid creation', async () => {
  const draft: ResourceChange = {
    id: 'rch-89de0c582e98346842ce7cc0e69f9d66', state: 'awaiting_confirmation',
    base_revision: 0, revision: null, can_confirm: true,
    preview: { intent: { operation: 'prepare_colab', requirements: { variant: 'VARIANT_GPU' } } },
  };
  const spec = { variant: 'VARIANT_GPU', accelerator: 'T4', shape: 'SHAPE_STANDARD' };
  const prepare = vi.fn().mockResolvedValue({ ...draft, state: 'colab_offered', colab: { spec } });
  const confirm = vi.fn().mockResolvedValue({ ...draft, state: 'applying', colab: { spec } });
  const client = { resourceChange: vi.fn().mockResolvedValue(draft), prepareResourceChange: prepare, confirmResourceChange: confirm };
  const close = openResourceChange({ client } as unknown as DevicesStore, draft.id, vi.fn());
  try {
    await vi.waitFor(() => expect(document.body.textContent).toContain(t('devicesPage.colab.offer')));
    expect(document.body.textContent).toContain('T4');
    expect(prepare).toHaveBeenCalledWith(draft.id);
    expect(confirm).not.toHaveBeenCalled();
    const create = Array.from(document.querySelectorAll('button'))
      .find(button => button.textContent === t('devicesPage.colab.create'))!;
    create.click();
    await vi.waitFor(() => expect(document.body.textContent).toContain(t('devicesPage.colab.pending')));
    expect(confirm).toHaveBeenCalledOnce();
  } finally {
    close();
  }
});

it('shows command execution before confirming a writable paired workspace grant', async () => {
  const draft: ResourceChange = {
    id: 'rch-89de0c582e98346842ce7cc0e69f9d66', state: 'awaiting_confirmation',
    base_revision: 5, revision: null, can_confirm: true,
    preview: { node_name: 'Build server', address: 'tofu://workspace/project/files/', intent: {
      operation: 'register_workspace', name: 'Project', workspace_root: '/srv/project',
      workspace_write: true, workspace_exec: true,
      native: { node_id: 'build-node', root_id: 'build-project', filesystem_id: 'build-volume' },
    } },
  };
  const confirm = vi.fn();
  const client = { resourceChange: vi.fn().mockResolvedValue(draft), confirmResourceChange: confirm };
  const close = openResourceChange({ client } as unknown as DevicesStore, draft.id, vi.fn());
  try {
    await vi.waitFor(() => expect(document.body.textContent).toContain(t('devicesPage.tierLong.exec')));
    expect(document.body.textContent).toContain('/srv/project');
    expect(document.body.textContent).toContain('Build server');
    expect(document.body.textContent).toContain('tofu://workspace/project/files/');
    expect(confirm).not.toHaveBeenCalled();
  } finally {
    close();
  }
});

it('shows the live binding and write scope when enabling workspace execution', async () => {
  const change: ResourceChange = {
    id: 'rch-89de0c582e98346842ce7cc0e69f9d66', state: 'awaiting_confirmation',
    base_revision: 5, revision: null, can_confirm: true,
    preview: { intent: { operation: 'enable_workspace_execution', workspace: 'Reports' },
      address: 'tofu://workspace/reports/live/' },
    workspace_execution_review: { node_id: 'archive', path: '/archive/reports',
      addresses: ['tofu://workspace/reports/live/', 'tofu://workspace/shared/reports/'] },
  };
  const confirm = vi.fn().mockResolvedValue({ ...change, state: 'applied' });
  const client = { resourceChange: vi.fn().mockResolvedValue(change), confirmResourceChange: confirm };
  const close = openResourceChange({ client, refresh: vi.fn() } as unknown as DevicesStore, change.id, vi.fn());
  try {
    await vi.waitFor(() => expect(document.body.textContent).toContain('/archive/reports'));
    expect(document.body.textContent).toContain('tofu://workspace/reports/live/');
    expect(document.body.textContent).toContain('tofu://workspace/shared/reports/');
    expect(document.body.textContent).toContain(t('devicesPage.change.workspaceExecutionReview'));
    expect(confirm).not.toHaveBeenCalled();
    Array.from(document.querySelectorAll('button'))
      .find(button => button.textContent === t('devicesPage.wizard.confirm'))!.click();
    await vi.waitFor(() => expect(confirm).toHaveBeenCalledWith(change.id));
  } finally {
    close();
  }
});

it('hands a settled Colab allocation to the ordinary chat composer', async () => {
  const draft: ResourceChange = {
    id: 'rch-89de0c582e98346842ce7cc0e69f9d66', state: 'applied',
    base_revision: 0, revision: null, can_confirm: true,
    preview: { intent: { operation: 'prepare_colab' } },
    colab: {
      spec: { variant: 'VARIANT_CPU', accelerator: 'NONE', shape: 'SHAPE_STANDARD' },
      runtime: 'runtimes/assigned', outcome: 'reused',
    },
  };
  const openChat = vi.fn();
  const client = { resourceChange: vi.fn().mockResolvedValue(draft) };
  const close = openResourceChange({ client } as unknown as DevicesStore, draft.id, vi.fn(), openChat);
  try {
    await vi.waitFor(() => expect(document.body.textContent).toContain('runtimes/assigned'));
    const action = Array.from(document.querySelectorAll('button'))
      .find(button => button.textContent === t('devicesPage.resources.openInChat'))!;
    action.click();
    expect(openChat).toHaveBeenCalledWith(draft.id);
  } finally {
    close();
  }
});

it('shows the exact saved workspace dependencies before approval', async () => {
  const draft: ResourceChange = {
    id: 'rch-89de0c582e98346842ce7cc0e69f9d66', state: 'awaiting_confirmation',
    base_revision: 4, revision: null, can_confirm: true,
    preview: { intent: { operation: 'set_workspace_requirements', workspace: 'Reports',
      workspace_requirements: { runtimes: ['git', 'cargo'], services: { DATABASE_ADDR: 'tofu://service/reports' } } } },
  };
  const confirm = vi.fn().mockResolvedValue({ ...draft, state: 'applied', revision: 5 });
  const store = { client: { confirmResourceChange: confirm }, refresh: vi.fn() } as unknown as DevicesStore;
  const close = openResourceChange(store, draft.id, vi.fn(), undefined, draft);
  try {
    expect(document.body.textContent).toContain('Reports');
    expect(document.body.textContent).toContain('git, cargo');
    expect(document.body.textContent).toContain('DATABASE_ADDR');
    expect(document.body.textContent).toContain('tofu://service/reports');
    expect(confirm).not.toHaveBeenCalled();
    Array.from(document.querySelectorAll('button'))
      .find(button => button.textContent === t('devicesPage.wizard.confirm'))!.click();
    await vi.waitFor(() => expect(confirm).toHaveBeenCalledWith(draft.id));
  } finally {
    close();
  }
});

it('reviews the workspace destination and displays the verified move receipt', async () => {
  const draft: ResourceChange = {
    id: 'rch-89de0c582e98346842ce7cc0e69f9d66', state: 'awaiting_confirmation',
    base_revision: 4, revision: null, can_confirm: true,
    preview: { intent: { operation: 'move_workspace', workspace_id: 'project', target_resource_id: 'backup-root' } },
    workspace_move_review: {
      register_destination: true,
      workspace_name: 'Sample Project', address: 'tofu://workspace/project/files/',
      source: { node: 'home', name: 'Tofu Home', path: '/srv/project' },
      destination: { node: 'backup', name: 'Backup server', path: '/archive/project' },
    },
    workspace_execution_review: {
      node_id: 'backup', path: '/archive/project',
      addresses: ['tofu://workspace/project/files/', 'tofu://workspace/other/files/'],
    },
  };
  const confirm = vi.fn().mockResolvedValue({
    ...draft, state: 'applied', revision: 5,
    workspace_migration: {
      workspace_id: 'project', alias: 'files', source_resource: 'home-root', target_resource: 'backup-root',
      version: { sha256: 'a'.repeat(64), bytes: 5, files: 1 },
    },
  });
  const refresh = vi.fn().mockResolvedValue(undefined);
  const client = { resourceChange: vi.fn().mockResolvedValue(draft), confirmResourceChange: confirm };
  const close = openResourceChange({ client, refresh } as unknown as DevicesStore, draft.id, vi.fn());
  try {
    await vi.waitFor(() => expect(document.body.textContent).toContain('Backup server · /archive/project'));
    expect(document.body.textContent).toContain('Tofu Home · /srv/project');
    expect(document.body.textContent).toContain(t('devicesPage.change.workspaceMoveRegisterDestination'));
    expect(document.body.textContent).toContain(t('devicesPage.change.workspaceExecutionReview'));
    expect(document.body.textContent).toContain('tofu://workspace/other/files/');
    expect(document.body.textContent).toContain('tofu://workspace/project/files/');
    expect(confirm).not.toHaveBeenCalled();
    Array.from(document.querySelectorAll('button'))
      .find(button => button.textContent === t('devicesPage.wizard.confirm'))!.click();
    await vi.waitFor(() => expect(document.body.textContent).toContain(t('devicesPage.change.workspaceBytes')));
    expect(document.body.textContent).toContain(t('devicesPage.change.workspaceBytes'));
    expect(confirm).toHaveBeenCalledWith(draft.id, { workspace_exec: true });
    expect(refresh).toHaveBeenCalledOnce();
  } finally {
    close();
  }
});

it('shows the exact service readiness URL before approving the endpoint switch', async () => {
  const draft: ResourceChange = {
    id: 'rch-89de0c582e98346842ce7cc0e69f9d66', state: 'awaiting_confirmation',
    base_revision: 4, revision: null, can_confirm: true,
    preview: { intent: {
      operation: 'move_service', service_id: 'metrics',
      endpoint: 'https://new.example.test/v1', health_endpoint: 'https://new.example.test/ready',
    } },
  };
  const confirm = vi.fn().mockResolvedValue({
    ...draft, state: 'applied', revision: 5,
    service_endpoint: {
      service_id: 'metrics', source: 'https://old.example.test/v1', target: 'https://new.example.test/v1',
      readiness_endpoint: 'https://new.example.test/ready',
    },
  });
  const refresh = vi.fn().mockResolvedValue(undefined);
  const client = { resourceChange: vi.fn().mockResolvedValue(draft), confirmResourceChange: confirm };
  const close = openResourceChange({ client, refresh } as unknown as DevicesStore, draft.id, vi.fn());
  try {
    await vi.waitFor(() => expect(document.body.textContent).toContain('https://new.example.test/ready'));
    expect(document.body.textContent).toContain('https://new.example.test/v1');
    expect(confirm).not.toHaveBeenCalled();
    Array.from(document.querySelectorAll('button'))
      .find(button => button.textContent === t('devicesPage.wizard.confirm'))!.click();
    await vi.waitFor(() => expect(document.body.textContent).toContain('https://old.example.test/v1'));
    expect(confirm).toHaveBeenCalledWith(draft.id);
    expect(refresh).toHaveBeenCalledOnce();
  } finally {
    close();
  }
});

it('prepares the exact model connection review before confirming the switch', async () => {
  const draft: ResourceChange = {
    id: 'rch-89de0c582e98346842ce7cc0e69f9d66', state: 'awaiting_confirmation',
    base_revision: 0, revision: null, can_confirm: true,
    preview: { intent: {
      operation: 'move_model_endpoint', deployment_id: 'deployment', target_connection_id: 'new',
    } },
  };
  const prepared: ResourceChange = {
    ...draft, state: 'model_endpoint_reviewed', base_revision: 4,
    model_endpoint: {
      deployment: 'deployment', offering: 'offering', wire_model: 'model-wire',
      before: { id: 'old', target: { endpoint: 'https://old.example.test/v1', readiness: 'https://old.example.test/v1/models' } },
      after: { id: 'new', target: { endpoint: 'https://new.example.test/v1', readiness: 'https://new.example.test/v1/models' } },
    },
  };
  const prepare = vi.fn().mockResolvedValue(prepared);
  const confirm = vi.fn().mockResolvedValue({ ...prepared, state: 'applied', revision: 5 });
  const refresh = vi.fn().mockResolvedValue(undefined);
  const client = {
    resourceChange: vi.fn().mockResolvedValue(draft), prepareResourceChange: prepare, confirmResourceChange: confirm,
  };
  const close = openResourceChange({ client, refresh } as unknown as DevicesStore, draft.id, vi.fn());
  try {
    await vi.waitFor(() => expect(document.body.textContent).toContain('https://new.example.test/v1/models'));
    expect(document.body.textContent).toContain('model-wire');
    expect(prepare).toHaveBeenCalledExactlyOnceWith(draft.id);
    expect(confirm).not.toHaveBeenCalled();
    Array.from(document.querySelectorAll('button'))
      .find(button => button.textContent === t('devicesPage.wizard.confirm'))!.click();
    await vi.waitFor(() => expect(document.body.textContent).toContain(t('devicesPage.change.applied')));
    expect(confirm).toHaveBeenCalledWith(draft.id);
    expect(refresh).toHaveBeenCalledOnce();
  } finally {
    close();
  }
});

it.each([
  ['share_public_page', 'devicesPage.change.sharePublicPageReview', false],
  ['revoke_public_page', 'devicesPage.change.revokePublicPageReview', false],
  ['share_public_site', 'devicesPage.change.sharePublicSiteReview', false],
  ['revoke_public_site', 'devicesPage.change.revokePublicSiteReview', false],
  ['share_public_site', 'devicesPage.change.followDelegatedSiteReview', true],
  ['share_public_page_from_site', 'devicesPage.change.sharePublicPageFromSiteReview', false],
  ['share_public_page_from_site', 'devicesPage.change.followDelegatedPageFromSiteReview', true],
] as const)('shows the public web scope for %s before approval', async (operation, description, followsDelegation) => {
  const site = 'https://pages.example.test/';
  const endpoint = operation === 'share_public_site' || operation === 'revoke_public_site' ? site : `${site}article`;
  const draft: ResourceChange = {
    id: 'rch-89de0c582e98346842ce7cc0e69f9d66', state: 'awaiting_confirmation',
    base_revision: 4, revision: null, can_confirm: true,
    preview: { intent: operation === 'share_public_site'
      ? { operation, endpoint, paired_nodes: true, follow_delegated_providers: followsDelegation }
      : operation === 'share_public_page_from_site'
        ? { operation, endpoint, follow_delegated_providers: followsDelegation }
        : { operation, endpoint },
    ...(operation === 'share_public_page_from_site' ? { site } : {}) },
  };
  const confirm = vi.fn().mockResolvedValue({ ...draft, state: 'applied', revision: 5 });
  const store = { client: { resourceChange: vi.fn().mockResolvedValue(draft), confirmResourceChange: confirm }, refresh: vi.fn() };
  const close = openResourceChange(store as unknown as DevicesStore, draft.id, vi.fn());
  try {
    const dialog = document.querySelector('dialog');
    await vi.waitFor(() => expect(dialog?.textContent).toContain(endpoint));
    expect(dialog?.textContent).toContain(t(description));
    const peerScope = t('devicesPage.change.shareWithPairedNodes');
    if (operation === 'share_public_page_from_site') {
      expect([...dialog!.querySelectorAll('dd')].map(node => node.textContent)).toContain(site);
    }
    if (operation === 'share_public_site' || operation === 'share_public_page_from_site') {
      expect(dialog?.textContent).toContain(peerScope);
    }
    else expect(dialog?.textContent).not.toContain(peerScope);
    expect(confirm).not.toHaveBeenCalled();
    const button = [...dialog!.querySelectorAll('button')]
      .find(node => node.textContent === t('devicesPage.wizard.confirm'));
    button?.click();
    const expectedArguments = followsDelegation ? [draft.id, true] : [draft.id];
    await vi.waitFor(() => expect(confirm).toHaveBeenCalledExactlyOnceWith(...expectedArguments));
  } finally {
    close();
  }
});

it('shows each approved scope and confirms a grouped review once', async () => {
  const binding = 'tofu://workspace/reports/files/';
  const draft: ResourceChange = {
    id: 'rch-89de0c582e98346842ce7cc0e69f9d66', state: 'awaiting_confirmation',
    base_revision: 4, revision: null, can_confirm: true,
    preview: { intent: {
      operation: 'approve_command_access', follow_delegated_providers: true,
      changes: [
        {
          preview: { intent: { operation: 'enable_workspace_execution', workspace: binding } },
          workspace_execution_review: { node_id: 'worker', path: '/srv/reports', addresses: [binding] },
        },
        { preview: { intent: { operation: 'share_public_page', endpoint: 'https://example.test/report',
          paired_nodes: true, follow_delegated_providers: true } } },
        { preview: { intent: { operation: 'set_public_web_audience', endpoint: 'https://example.test/data',
          scope: 'page', paired_nodes: true } } },
        { preview: { address: 'tofu://service/metrics', intent: {
          operation: 'extend_named_service_access', service_id: 'metrics',
          consumer: 'worker', endpoint: 'tcp://metrics.internal:5432', providers: ['provider'],
        } } },
      ],
    } },
  };
  const confirm = vi.fn().mockResolvedValue({ ...draft, state: 'applied', revision: 5 });
  const client = { resourceChange: vi.fn().mockResolvedValue(draft), confirmResourceChange: confirm };
  const close = openResourceChange({ client, refresh: vi.fn() } as unknown as DevicesStore, draft.id, vi.fn());
  try {
    await vi.waitFor(() => expect(document.body.textContent).toContain(binding));
    expect(document.body.textContent).toContain('/srv/reports');
    expect(document.body.textContent).toContain('https://example.test/report');
    expect(document.body.textContent).toContain('https://example.test/data');
    expect(document.body.textContent).toContain(t('devicesPage.change.followDelegatedPageReview'));
    expect(document.body.textContent).toContain(t('devicesPage.change.shareWithPairedNodes'));
    expect(document.body.textContent).toContain('tcp://metrics.internal:5432');
    expect(confirm).not.toHaveBeenCalled();
    const buttons = [...document.querySelectorAll<HTMLButtonElement>('dialog button')]
      .filter(node => node.textContent === t('devicesPage.wizard.confirm'));
    expect(buttons).toHaveLength(1);
    buttons[0].click();
    await vi.waitFor(() => expect(confirm).toHaveBeenCalledExactlyOnceWith(draft.id, true));
  } finally {
    close();
  }
});

it('shows a replacement preview and confirms its new ID only on a separate click', async () => {
  const intent = { operation: 'share_public_page', endpoint: 'https://example.test/report' } as const;
  const stale: ResourceChange = {
    id: 'rch-' + 'a'.repeat(32), state: 'revision_changed', base_revision: 3, revision: 4,
    preview: { intent }, can_confirm: true,
  };
  const replacement: ResourceChange = {
    ...stale, id: 'rch-' + 'b'.repeat(32), state: 'awaiting_confirmation', base_revision: 4, revision: null,
    preview: { intent: { ...intent, endpoint: 'https://example.test/updated-report' } },
  };
  const refreshDraft = vi.fn().mockResolvedValue(replacement);
  const confirm = vi.fn().mockResolvedValue({ ...replacement, state: 'applied', revision: 5 });
  const client = { confirmResourceChange: confirm };
  const focusDraft = vi.fn(() => expect(document.querySelector('dialog[open]')).toBeNull());
  const draftFollowup = vi.fn(() => focusDraft);
  const close = openResourceChange({ client, refresh: vi.fn() } as unknown as DevicesStore, stale.id,
    vi.fn(), undefined, stale, { replaceReview: refreshDraft, draftFollowup });
  const button = (label: string) => [...document.querySelectorAll<HTMLButtonElement>('dialog button')]
    .find(node => node.textContent === label);
  try {
    expect(button(t('devicesPage.wizard.confirm'))).toBeUndefined();
    expect(button(t('devicesPage.change.draftFollowup'))).toBeUndefined();
    button(t('devicesPage.retry'))?.click();
    await vi.waitFor(() => expect(document.body.textContent).toContain('https://example.test/updated-report'));
    expect(refreshDraft).toHaveBeenCalledExactlyOnceWith(stale.id);
    expect(confirm).not.toHaveBeenCalled();
    button(t('devicesPage.wizard.confirm'))?.click();
    await vi.waitFor(() => expect(confirm).toHaveBeenCalledExactlyOnceWith(replacement.id));
    await vi.waitFor(() => expect(button(t('devicesPage.change.draftFollowup'))).toBeDefined());
    expect(draftFollowup).not.toHaveBeenCalled();
    button(t('devicesPage.change.draftFollowup'))?.click();
    expect(draftFollowup).toHaveBeenCalledExactlyOnceWith({ ...replacement, state: 'applied', revision: 5 });
    expect(focusDraft).toHaveBeenCalledOnce();
  } finally {
    close();
  }
});
