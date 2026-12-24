// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import { filterSettingsTabs, installSettingsTabFilter } from './tab-filter';

describe('settings tab filter', () => {
  it('filters tabs by label/alias and hides empty groups', () => {
    document.body.innerHTML = `
      <nav class="settings-tabs">
        <div class="settings-tab-search-wrap">
          <input id="settingsTabSearch" type="search" />
        </div>
        <button class="settings-tab" data-tab="general">通用</button>
        <div class="settings-tab-group" id="gModels">模型接入</div>
        <button class="settings-tab" data-tab="api">服务商</button>
        <button class="settings-tab" data-tab="oauth">订阅登录</button>
        <div class="settings-tab-group" id="gSys">系统</div>
        <button class="settings-tab" data-tab="database">数据库</button>
      </nav>
    `;
    const nav = document.querySelector('.settings-tabs') as HTMLElement;
    const first = filterSettingsTabs(nav, 'sqlite');
    expect(first?.dataset.tab).toBe('database');
    expect((document.getElementById('gModels') as HTMLElement).hidden).toBe(true);
    expect((document.getElementById('gSys') as HTMLElement).hidden).toBe(false);
    expect((nav.querySelector('[data-tab="api"]') as HTMLElement).hidden).toBe(true);
    expect((nav.querySelector('[data-tab="database"]') as HTMLElement).hidden).toBe(false);

    // Clearing restores everything
    filterSettingsTabs(nav, '');
    expect((document.getElementById('gModels') as HTMLElement).hidden).toBe(false);
    expect((nav.querySelector('[data-tab="api"]') as HTMLElement).hidden).toBe(false);
  });

  it('activates top match on Enter and clears query on Escape', () => {
    document.body.innerHTML = `
      <nav class="settings-tabs">
        <input id="settingsTabSearch" type="search" />
        <button class="settings-tab" data-tab="network">网络</button>
        <button class="settings-tab" data-tab="mcp">MCP</button>
      </nav>
    `;
    const dispose = installSettingsTabFilter(document);
    const input = document.getElementById('settingsTabSearch') as HTMLInputElement;
    const netBtn = document.querySelector('[data-tab="network"]') as HTMLButtonElement;
    const clicked = vi.fn();
    netBtn.addEventListener('click', clicked);

    input.value = 'proxy';
    input.dispatchEvent(new Event('input'));
    input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
    expect(clicked).toHaveBeenCalledTimes(1);

    input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    expect(input.value).toBe('');
    dispose();
  });

  it('syncs the mobile destination picker when filtering consolidated hubs', () => {
    document.body.innerHTML = `
      <nav class="settings-tabs">
        <div class="settings-tab-search-wrap">
          <input id="settingsTabSearch" type="search" />
        </div>
        <select id="settingsTabSelect"></select>
        <button class="settings-tab" data-tab="general">General</button>
        <button class="settings-tab" data-tab="models-hub">Models &amp; Access</button>
        <button class="settings-tab" data-tab="system">System &amp; Storage</button>
      </nav>
    `;
    const nav = document.querySelector('.settings-tabs') as HTMLElement;
    const select = document.getElementById('settingsTabSelect') as HTMLSelectElement;
    const first = filterSettingsTabs(nav, 'oauth');
    expect(first?.dataset.tab).toBe('models-hub');
    expect(Array.from(select.options).map((o) => o.value)).toEqual(['models-hub']);

    filterSettingsTabs(nav, '');
    expect(Array.from(select.options).map((o) => o.value)).toEqual(['general', 'models-hub', 'system']);
  });
});
