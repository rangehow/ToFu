// @vitest-environment jsdom
import { afterEach, describe, expect, it } from 'vitest';
import { stgDownloadLinks, type DesktopStatus } from './client-downloads';

describe('Settings desktop client downloads card', () => {
  afterEach(() => {
    document.documentElement.lang = '';
  });

  it('renders attested native Rust Windows portable ZIP with format badge, SHA-256, and quick-start tip', () => {
    document.documentElement.lang = 'zh-CN';
    const status: DesktopStatus = {
      server_version: '0.19.4',
      visitor_os: 'windows',
      distribution_status: 'ready',
      download_url: 'https://github.com/rangehow/ToFu/releases/latest',
      downloads: [
        {
          os: 'windows',
          arch: 'x86_64',
          label: 'Windows (x64) portable ZIP',
          filename: 'Tofu-0.19.4-windows-x86_64.zip',
          url: 'http://localhost:15000/api/v4/desktop/download/Tofu-0.19.4-windows-x86_64.zip',
          version: '0.19.4',
          older_than_server: false,
          size: 89_128_960,
          runtime_kind: 'rust-native',
          format: 'zip',
          sha256: 'abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890',
          server_commit: '24007ef6656aafc3d754c5039b2991c1e5999944',
        },
      ],
    };

    const html = stgDownloadLinks(status, 'x86');
    expect(html).toContain('Tofu-0.19.4-windows-x86_64.zip');
    expect(html).toContain('原生 Rust · 绿色便携 ZIP');
    expect(html).toContain('SHA-256 abcdef12…');
    expect(html).toContain('v0.19.4');
    expect(html).toContain('双击 Tofu.exe');
    expect(html).not.toContain('Tofu-Setup-');
  });

  it('surfaces an honest quarantine notice when legacy pre-Rust .exe installers are blocked', () => {
    document.documentElement.lang = 'zh-CN';
    const status: DesktopStatus = {
      server_version: '0.19.4',
      visitor_os: 'windows',
      distribution_status: 'legacy_quarantined',
      download_url: 'https://github.com/rangehow/ToFu/releases/latest',
      downloads: [],
      rejected_downloads: [
        {
          os: 'windows',
          filename: 'Tofu-Setup-0.19.4-win64.exe',
          version: '0.19.4',
          source: 'built',
          reason: 'legacy_pre_rust_installer',
          legacy: true,
        },
      ],
    };

    const html = stgDownloadLinks(status, 'x86');
    expect(html).toContain('已自动拦截旧版安装包');
    expect(html).toContain('stg-desktop-status-card--quarantined');
    expect(html).toContain('data-distribution-status="legacy_quarantined"');
    expect(html).toContain('stg-desktop-cta');
    expect(html).toContain('Tofu-Setup-0.19.4-win64.exe');
    expect(html).toContain('Tofu-0.19.4-windows-x86_64.zip');
    expect(html).not.toContain('⚠️');
    expect(html).not.toContain('/api/v4/desktop/download/');
    expect(html).toContain('https://github.com/rangehow/ToFu/releases/latest');

    // English UI also renders clear quarantine explanation, direct releases CTA, and companion guidance.
    document.documentElement.lang = 'en';
    const enHtml = stgDownloadLinks(status, 'x86');
    expect(enHtml).toContain('Legacy pre-Rust installer quarantined');
    expect(enHtml).toContain('Get verified Rust release');
    expect(enHtml).toContain('Tofu.exe');
    expect(enHtml).not.toContain('⚠️');
  });

  it('flags verified bundles that are older than server_version', () => {
    document.documentElement.lang = 'en';
    const status: DesktopStatus = {
      server_version: '0.20.0',
      visitor_os: 'windows',
      distribution_status: 'outdated',
      download_url: 'https://github.com/rangehow/ToFu/releases/latest',
      downloads: [
        {
          os: 'windows',
          arch: 'x86_64',
          label: 'Windows (x64) portable ZIP',
          filename: 'Tofu-0.19.4-windows-x86_64.zip',
          url: 'http://localhost:15000/api/v4/desktop/download/Tofu-0.19.4-windows-x86_64.zip',
          version: '0.19.4',
          older_than_server: true,
          size: 80_000_000,
          runtime_kind: 'rust-native',
          format: 'zip',
          sha256: '1111222233334444555566667777888899990000aaaabbbbccccddddeeeeffff',
        },
      ],
    };

    const html = stgDownloadLinks(status, 'x86');
    expect(html).toContain('Older than server');
    expect(html).toContain('Native Rust · Portable ZIP');
    expect(html).toContain('stg-desktop-older');
  });
});
