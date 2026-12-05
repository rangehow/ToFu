// @vitest-environment jsdom
import { afterEach, expect, it, vi } from 'vitest';
import { createAuthSourcesEndpoints } from '../../api/endpoint-registry/auth-sources';
import { createEndpointPorts } from '../../api/endpoint-registry/ports';
import { apiTransport } from '../../api/transport';
import { featureRegistry } from '../../feature-registry';
import { destroyAuthSources, renderAuthSources } from './auth-sources';

afterEach(() => {
  destroyAuthSources();
  document.documentElement.removeAttribute('data-tofu-browser-bridge');
  document.body.replaceChildren();
  delete featureRegistry.Api;
  vi.unstubAllGlobals();
});

it.each(['', 'local&browser'])('uses the browser that marked this page (%s)', async (clientId) => {
  document.body.innerHTML = '<div id="authSourcesList"></div>';
  if (clientId) document.documentElement.setAttribute('data-tofu-browser-bridge', clientId);
  const paths: string[] = [];
  vi.stubGlobal('fetch', vi.fn(async (input: string) => {
    const url = new URL(input, window.location.href);
    paths.push(url.pathname + url.search);
    const data = url.pathname === '/api/v4/auth-sources'
      ? { sources: [{ domain: 'fixture.invalid' }] }
      : { extension: true, live_session: true };
    return new Response(JSON.stringify({ data, meta: {} }), {
      headers: { 'content-type': 'application/json' },
    });
  }));
  featureRegistry.Api = {
    authSources: createAuthSourcesEndpoints(createEndpointPorts(apiTransport, () => 'en')),
  };

  await renderAuthSources();

  const path = '/api/v4/auth-sources/fixture.invalid/live-session';
  expect(paths).toEqual([
    '/api/v4/auth-sources',
    clientId ? path + '?clientId=local%26browser' : path,
  ]);
});
