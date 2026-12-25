// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { featureRegistry } from '../../feature-registry';
import {
  clearPaperProjectOverviewCaches,
  getCachedPdfThumbnail,
  renderPdfCoverThumbnail,
} from './project-overview-client';

const registry = featureRegistry as unknown as Record<string, unknown>;
const originalGetContext = HTMLCanvasElement.prototype.getContext;
const originalToDataURL = HTMLCanvasElement.prototype.toDataURL;

beforeEach(() => {
  clearPaperProjectOverviewCaches();
  let renderSerial = 0;
  const getDocument = vi.fn(() => {
    renderSerial += 1;
    const serial = renderSerial;
    const page = {
      getViewport: ({ scale = 1 }: { scale?: number }) => ({ width: 100 * scale, height: 140 * scale }),
      render: () => ({ promise: Promise.resolve(serial) }),
    };
    const doc = {
      getPage: vi.fn(async () => page),
      destroy: vi.fn(async () => {}),
    };
    return {
      promise: Promise.resolve(doc),
      destroy: vi.fn(async () => {}),
    };
  });
  registry.pdfjsLib = { getDocument, GlobalWorkerOptions: { workerSrc: '' } };
  HTMLCanvasElement.prototype.getContext = vi.fn(() => ({})) as unknown as typeof originalGetContext;
  HTMLCanvasElement.prototype.toDataURL = function toDataURL() {
    return `data:image/png;base64,render-${renderSerial}`;
  } as typeof originalToDataURL;
});

afterEach(() => {
  delete registry.pdfjsLib;
  HTMLCanvasElement.prototype.getContext = originalGetContext;
  HTMLCanvasElement.prototype.toDataURL = originalToDataURL;
  clearPaperProjectOverviewCaches();
});

it('re-renders a PDF cover thumbnail when a same-URL revision replaces the bytes', async () => {
  const url = '/api/v4/paper/project-asset?project=abc&file=main.pdf';
  expect(await renderPdfCoverThumbnail(url, 40, undefined, '1000:1:fresh')).toBe(
    'data:image/png;base64,render-1',
  );
  expect(await renderPdfCoverThumbnail(url, 40, undefined, '1000:1:fresh')).toBe(
    'data:image/png;base64,render-1',
  );
  expect(getCachedPdfThumbnail(url, '1000:1:fresh')).toBe('data:image/png;base64,render-1');

  expect(await renderPdfCoverThumbnail(url, 40, undefined, '2000:2:fresh')).toBe(
    'data:image/png;base64,render-2',
  );
  expect(getCachedPdfThumbnail(url, '2000:2:fresh')).toBe('data:image/png;base64,render-2');
});
