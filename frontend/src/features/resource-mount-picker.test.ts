// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  closeResourceMountPicker,
  insertComposerResourceToken,
  toggleResourceMountPicker,
} from './resource-mount-picker';
import type { DevicesStore, DevicesSnapshot } from './devices/live';

function makeStore(): DevicesStore {
  const snapshot: DevicesSnapshot = {
    fleet: null,
    loading: false,
    disconnected: false,
    syncedAt: Date.now(),
    restartedAt: null,
    staleSources: [],
    ceilingReviews: new Map(),
    sources: {
      nodes: { state: 'ok', value: [] },
      permissions: { state: 'absent' },
      defaults: { state: 'absent' },
      browsers: { state: 'ok', value: [] },
      waits: { state: 'ok', value: [] },
      home: { state: 'absent' },
      fabric: {
        state: 'ok',
        value: {
          revision: 1,
          nodes: [],
          resource_center: {
            nodes: [{ id: 'gpu-box', name: 'Lab GPU', online: true, resources: [] }],
            workspaces: [{
              id: 'ws-paper',
              name: 'Paper Repo',
              bindings: [{ node_id: 'gpu-box', alias: 'paper', resource_id: 'r1', primary: true, uri: 'tofu://workspace/paper' }],
            }],
            services: [],
          },
        } as unknown as NonNullable<NonNullable<DevicesSnapshot['sources']>['fabric']> extends { state: 'ok'; value: infer V } ? V : never,
      },
      hub: {
        state: 'ok',
        value: {
          schema: 'tofu.resources.hub.v1',
          rev: 1,
          sources: {},
          can_manage: true,
          generated_at_ms: Date.now(),
          summary: {
            total: 2,
            online: 2,
            attention: 0,
            by_category: {
              nodes: { total: 0, online: 0, attention: 0 },
              compute: { total: 1, online: 1, attention: 0 },
              storage: { total: 1, online: 1, attention: 0 },
              knowledge: { total: 0, online: 0, attention: 0 },
              network: { total: 0, online: 0, attention: 0 },
              subscriptions: { total: 0, online: 0, attention: 0 },
            },
            highlights: {
              gpu_count: 1,
              colab_configured: true,
              colab_connected: true,
              gdrive_connected: false,
              cloud_drives: 1,
              workspaces: 1,
              proxies: 0,
              browsers: 0,
              remote_access_active: false,
              knowledge_sources: 0,
              mcp_servers: 0,
              channels: 0,
              subscriptions: 0,
              model_providers: 0,
            },
          },
          items: [
            {
              id: 'custom:baidu-main',
              category: 'storage',
              subtype: 'baidu_pan',
              name: 'Baidu Netdisk',
              provider: 'Baidu',
              status: 'online',
              summary: 'Connected',
              managed: true,
              source: 'cloud_registry',
              meta: { custom_id: 'baidu-main', cloud_driver: 'baidu_pan' },
              action: { kind: 'browse_drive' },
            },
            {
              id: 'colab:managed',
              category: 'compute',
              subtype: 'google_colab',
              name: 'Google Colab T4 GPU',
              provider: 'Google Colab',
              status: 'online',
              summary: 'T4 ready',
              managed: false,
              source: 'colab',
              action: { kind: 'open_colab' },
            },
          ],
          presets: [],
        },
      },
    },
  };
  return {
    snapshot: () => snapshot,
    subscribe: () => () => {},
    refresh: vi.fn().mockResolvedValue(undefined),
    client: {
      nodes: vi.fn(),
      permissions: vi.fn(),
      defaults: vi.fn(),
      browsers: vi.fn(),
      waits: vi.fn(),
      home: vi.fn(),
      pairCode: vi.fn(),
      confirm: vi.fn(),
      reject: vi.fn(),
      rename: vi.fn(),
      remove: vi.fn(),
      setCeiling: vi.fn(),
      setDefault: vi.fn(),
      listHubItemFiles: vi.fn().mockResolvedValue({
        item_id: 'baidu-main',
        name: 'Baidu Netdisk',
        driver: 'baidu_pan',
        path: '/',
        query: '',
        writable: true,
        files: [
          { id: 'd1', name: 'research', path: '/research', is_folder: true, size_bytes: 0 },
          { id: 'f1', name: 'report.pdf', path: '/research/report.pdf', is_folder: false, size_bytes: 1024 },
        ],
      }),
    },
  } as unknown as DevicesStore;
}

describe('resource-mount-picker', () => {
  afterEach(() => {
    closeResourceMountPicker();
    document.body.innerHTML = '';
  });

  it('inserts canonical @drive:// and tofu:// tokens cleanly at cursor', () => {
    const input = document.createElement('textarea');
    input.value = 'Summarize';
    input.selectionStart = input.value.length;
    input.selectionEnd = input.value.length;
    insertComposerResourceToken(input, '@drive://baidu-main/paper.pdf');
    expect(input.value).toBe('Summarize @drive://baidu-main/paper.pdf ');
  });

  it('browses drive files and mounts @drive://, Colab compute, and tofu:// workspace refs', async () => {
    const input = document.createElement('textarea');
    const host = document.createElement('div');
    host.className = 'input-actions';
    const trigger = document.createElement('button');
    host.append(trigger);
    document.body.append(host, input);

    const store = makeStore();
    toggleResourceMountPicker(trigger, { store, input: () => input, doc: document });

    // Browse files inside Baidu Netdisk and pick report.pdf
    const browseBtn = document.querySelector<HTMLButtonElement>('[data-mount-browse="baidu-main"]');
    expect(browseBtn).not.toBeNull();
    browseBtn!.click();

    await vi.waitFor(() => {
      expect(document.querySelector('[data-mount-insert="@drive://baidu-main/research/report.pdf"]')).not.toBeNull();
    });
    const browseNames = Array.from(document.querySelectorAll('.resource-mount-popover__name'));
    expect(browseNames.length).toBe(2);
    for (const el of browseNames) {
      expect(el.textContent).not.toMatch(/📁|📄/);
      expect(el.querySelector('svg')).not.toBeNull();
    }
    document.querySelector<HTMLButtonElement>('[data-mount-insert="@drive://baidu-main/research/report.pdf"]')!.click();
    expect(input.value).toContain('@drive://baidu-main/research/report.pdf');

    // Reopen and switch to Compute Nodes tab -> select Colab GPU
    toggleResourceMountPicker(trigger, { store, input: () => input, doc: document });
    document.querySelector<HTMLButtonElement>('[data-mount-tab="compute"]')!.click();
    const colabBtn = document.querySelector<HTMLButtonElement>('[data-mount-insert^="@compute://colab"]');
    expect(colabBtn).not.toBeNull();
    colabBtn!.click();
    expect(input.value).toContain('@compute://colab');

    // Reopen and switch to Workspaces tab -> mount tofu://workspace/paper
    toggleResourceMountPicker(trigger, { store, input: () => input, doc: document });
    document.querySelector<HTMLButtonElement>('[data-mount-tab="workspaces"]')!.click();
    const wsBtn = document.querySelector<HTMLButtonElement>('[data-mount-insert="tofu://workspace/paper"]');
    expect(wsBtn).not.toBeNull();
    wsBtn!.click();
    expect(input.value).toContain('tofu://workspace/paper');
  });
});
