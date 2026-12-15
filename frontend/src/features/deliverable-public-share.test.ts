// @vitest-environment jsdom
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import {
  publishDeliverablePublicPage,
  resolveShareUrl,
  type PublicDeliverableShare,
} from './deliverable-public-share';

beforeAll(() => {
  if (!HTMLDialogElement.prototype.showModal) {
    HTMLDialogElement.prototype.showModal = function showModal() {
      this.setAttribute('open', '');
    };
  }
  if (!HTMLDialogElement.prototype.close) {
    HTMLDialogElement.prototype.close = function close(returnValue?: string) {
      if (returnValue !== undefined) this.returnValue = returnValue;
      this.removeAttribute('open');
      this.dispatchEvent(new Event('close'));
    };
  }
});

describe('deliverable-public-share', () => {
  afterEach(() => {
    document.body.innerHTML = '';
  });

  it('prefers active tunnel public_url and falls back to origin + relative path', () => {
    const share: PublicDeliverableShare = {
      token: '1-0123456789abcdef0123456789abcdef',
      title: 'Q4 Deck',
      kind: 'slides',
      format: 'file',
      path: '/public/pages/1-0123456789abcdef0123456789abcdef',
      raw_path: '/public/pages/1-0123456789abcdef0123456789abcdef/raw',
      public_url: 'https://demo.trycloudflare.com/public/pages/1-0123456789abcdef0123456789abcdef',
      has_public_tunnel: true,
      created_at: 1700000000000,
      network_kind: 'network/public_page',
    };
    expect(resolveShareUrl(share, 'http://127.0.0.1:15000')).toBe(share.public_url);
    expect(resolveShareUrl({ ...share, public_url: null, has_public_tunnel: false }, 'http://127.0.0.1:15000'))
      .toBe('http://127.0.0.1:15000/public/pages/1-0123456789abcdef0123456789abcdef');
  });

  it('publishes deliverable via POST /api/v4/resources/public-pages and supports revoke', async () => {
    const share: PublicDeliverableShare = {
      token: '1-0123456789abcdef0123456789abcdef',
      title: 'Quarterly Video Summary',
      kind: 'video',
      format: 'video',
      artifact_id: 'art-42',
      path: '/public/pages/1-0123456789abcdef0123456789abcdef',
      raw_path: '/public/pages/1-0123456789abcdef0123456789abcdef/raw',
      public_url: null,
      has_public_tunnel: false,
      created_at: 1700000000000,
      network_kind: 'network/public_page',
    };
    const request = vi.fn().mockImplementation(async (path: string, opts?: { method?: string }) => {
      if (path === '/api/v4/resources/public-pages' && opts?.method === 'POST') {
        return { share };
      }
      if (path === `/api/v4/resources/public-pages/${share.token}` && opts?.method === 'DELETE') {
        return { revoked: true, token: share.token };
      }
      throw new Error(`Unexpected request: ${opts?.method} ${path}`);
    });
    const onOpenRemoteAccess = vi.fn();

    const result = await publishDeliverablePublicPage(
      { artifact_id: 'art-42', title: 'Quarterly Video Summary', kind: 'video' },
      { request, origin: 'http://127.0.0.1:15000', onOpenRemoteAccess, doc: document },
    );

    expect(result?.token).toBe(share.token);
    expect(request).toHaveBeenCalledWith('/api/v4/resources/public-pages', expect.objectContaining({
      method: 'POST',
      json: { artifact_id: 'art-42', title: 'Quarterly Video Summary', kind: 'video' },
    }));
    const urlInput = document.querySelector<HTMLInputElement>('.public-share-dialog__url-input');
    expect(urlInput?.value).toBe('http://127.0.0.1:15000/public/pages/1-0123456789abcdef0123456789abcdef');

    // Revoke link
    const revokeBtn = [...document.querySelectorAll('button')].find(b => b.classList.contains('ui-btn--danger'));
    expect(revokeBtn).toBeDefined();
    revokeBtn!.click();
    await vi.waitFor(() => {
      expect(request).toHaveBeenCalledWith(
        `/api/v4/resources/public-pages/${share.token}`,
        expect.objectContaining({ method: 'DELETE' }),
      );
    });
  });
});
