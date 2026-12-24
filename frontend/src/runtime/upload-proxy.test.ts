// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import proxySource from './sections/upload_proxy.js?raw';

function mountUploadProxy(env: Record<string, any>) {
  const fn = new Function(
    'runtimeScope',
    'pendingImages',
    'document',
    'sessionStorage',
    `${proxySource}\nreturn {
      pendingPdfTexts, pendingVideos, _DOC_EXTS, _getFileExt, _isArchiveFile,
      _vlmRestoreState, renderImagePreviews, _waitForImageProcessing,
      _waitForPendingArchives, _waitForPendingVideos, handleFileUpload,
      _handleImageDrop, handlePDFUpload, removeImage,
      ensureOwnedImageAttachment: typeof _ensureOwnedImageAttachment === 'function'
        ? _ensureOwnedImageAttachment : undefined,
    };`,
  );
  return fn(
    env.runtimeScope,
    env.pendingImages ?? [],
    document,
    env.sessionStorage ?? window.sessionStorage,
  );
}

describe('upload_proxy lazy facade', () => {
  afterEach(() => {
    document.body.innerHTML = '';
    sessionStorage.clear();
  });

  it('skips loading upload runtime during idle boot, empty sends, and archive/doc classification', async () => {
    document.body.innerHTML = '<div id="imagePreviews">stale</div>';
    const loader = vi.fn(async () => {});
    const scope: Record<string, any> = { _loadUploadRuntime: loader };
    const proxy = mountUploadProxy({ runtimeScope: scope });

    expect(proxy._getFileExt('report.TAR.GZ')).toBe('.gz');
    expect(proxy._isArchiveFile({ name: 'bundle.tar.gz', type: '' })).toBe(true);
    expect(proxy._DOC_EXTS.has('.rs')).toBe(true);

    await proxy._vlmRestoreState();
    proxy.renderImagePreviews();
    await proxy._waitForImageProcessing();
    await proxy._waitForPendingArchives();
    await proxy._waitForPendingVideos();

    expect(loader).not.toHaveBeenCalled();
    expect(document.getElementById('imagePreviews')!.innerHTML).toBe('');
  });

  it('loads upload runtime on demand when files are attached or saved VLM state exists', async () => {
    const handleDrop = vi.fn(async () => 'dropped');
    const restore = vi.fn(async () => 'restored');
    const scope: Record<string, any> = {};
    const loader = vi.fn(async () => {
      scope._handleImageDrop = handleDrop;
      scope._vlmRestoreState = restore;
    });
    scope._loadUploadRuntime = loader;

    sessionStorage.setItem('tofu_vlm_pending', JSON.stringify([{ name: 'scan.pdf' }]));
    const proxy = mountUploadProxy({ runtimeScope: scope });

    await proxy._vlmRestoreState();
    expect(loader).toHaveBeenCalledTimes(1);
    expect(restore).toHaveBeenCalledTimes(1);

    const fakeFile = { name: 'photo.png', type: 'image/png' };
    await proxy._handleImageDrop(fakeFile);
    expect(loader).toHaveBeenCalledTimes(1);
    expect(handleDrop).toHaveBeenCalledWith(fakeFile);
  });

  it('routes a new image reference through the lazy owner and keeps a retained reference local', async () => {
    const ensure = vi.fn(async () => ({ kind: 'image', attachmentId: 'new-image' }));
    const scope: Record<string, any> = {};
    const loader = vi.fn(async () => { scope._ensureOwnedImageAttachment = ensure; });
    scope._loadUploadRuntime = loader;
    const proxy = mountUploadProxy({ runtimeScope: scope });
    const retained = { attachmentId: 'kept-image', sourceUrl: '/kept.png' };
    const draft = { base64: 'iVBORw0KGgo=', mediaType: 'image/png' };
    const signal = new AbortController().signal;

    await expect(proxy.ensureOwnedImageAttachment(retained, signal))
      .resolves.toEqual({ kind: 'image', attachmentId: 'kept-image' });
    expect(loader).not.toHaveBeenCalled();
    await expect(proxy.ensureOwnedImageAttachment(draft, signal))
      .resolves.toEqual({ kind: 'image', attachmentId: 'new-image' });
    expect(loader).toHaveBeenCalledTimes(1);
    expect(ensure).toHaveBeenCalledWith(draft, signal);
  });
});
