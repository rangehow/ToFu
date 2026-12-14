// @vitest-environment jsdom
import { afterEach, describe, expect, it } from 'vitest';
import type { ConversationBlockViewModel } from '../../presentation/conversation-view-model';
import type { ClassicConversationRendererPorts } from './ports';
import { renderAttachmentsBlock } from './media-blocks';
import { renderTextBlock } from './text-blocks';

/* Unified media attachments (a lead's attached files, channel files) render as
 * a human's attachments do: an image as a thumbnail, any other file as a badge. */

afterEach(() => document.body.replaceChildren());

const ports = {
  renderSafeMarkdownHtml: (text: string) => text,
} as unknown as ClassicConversationRendererPorts;

const attachment = (attachmentId: string, name: string, mimeType: string) => ({
  attachmentId, kind: 'document' as const, name, status: 'ready' as const, mimeType,
  sizeBytes: 2048, sourceUrl: `/api/v4/media/attachments/${attachmentId}/source`,
});

const block = (mediaAttachments: ReturnType<typeof attachment>[]) => ({
  blockId: 'attachments', kind: 'attachments', identitySource: 'contract', source: {},
  images: [], videos: [], pdfTexts: [], mediaAttachments, conversationReferences: [], replyQuotes: [],
}) as unknown as Extract<ConversationBlockViewModel, { kind: 'attachments' }>;

describe('media attachment presentation', () => {
  it('shows an image attachment as a thumbnail and other files as badges', () => {
    const node = document.createElement('div');
    renderAttachmentsBlock(node, block([
      attachment('img1', 'login.png', 'image/png'),
      attachment('bin1', 'model.weights', 'application/octet-stream'),
    ]), ports);
    const thumb = node.querySelector<HTMLButtonElement>('.msg-image-grid .msg-img-thumb');
    expect(thumb?.dataset.conversationAction).toBe('open-media');
    expect(thumb?.dataset.operation).toBe('img1');
    expect(thumb?.querySelector('img')?.getAttribute('src')).toBe('/api/v4/media/attachments/img1/source');
    const badges = [...node.querySelectorAll<HTMLElement>('.pdf-attach-badge')];
    expect(badges.map((badge) => badge.dataset.operation)).toEqual(['bin1']);
    expect(badges[0].title).toBe('model.weights');
  });

  it('renders Rust camelCase projection.videos as enabled playable cards, sizeBytes on images, and kind=image attachments', () => {
    const node = document.createElement('div');
    renderAttachmentsBlock(node, {
      blockId: 'attachments',
      kind: 'attachments',
      identitySource: 'contract',
      source: {},
      images: [
        {
          preview: '/api/v4/media/attachments/img_rust_1/content',
          sizeBytes: 262_144,
          caption: 'Rust uploaded screenshot',
        },
      ],
      videos: [
        {
          attachmentId: 'vid_rust_1',
          name: 'demo.mp4',
          sourceUrl: '/api/v4/media/attachments/vid_rust_1/content',
          previewUrl: '/api/v4/media/attachments/vid_rust_1/preview',
          durationSeconds: 12,
          sizeBytes: 4_194_304,
          status: 'ready',
        },
      ],
      pdfTexts: [],
      mediaAttachments: [
        {
          attachmentId: 'img_att_1',
          kind: 'image',
          name: 'chart.png',
          status: 'ready',
          mimeType: 'image/png',
          sizeBytes: 16_384,
          sourceUrl: '/api/v4/media/attachments/img_att_1/content',
        },
      ],
      conversationReferences: [],
      replyQuotes: [],
    } as unknown as Extract<ConversationBlockViewModel, { kind: 'attachments' }>, ports);

    // Image with Rust `sizeBytes` (no `sizeKB`) must NEVER render "?KB".
    const imgSizes = [...node.querySelectorAll<HTMLElement>('.msg-img-size')].map((el) => el.textContent);
    expect(imgSizes[0]).not.toContain('?KB');
    expect(imgSizes[0]).toContain('256');

    // Canonical `kind: "image"` in `projection.attachments` renders as thumbnail.
    const unifiedImg = node.querySelector<HTMLButtonElement>('.msg-img-thumb[data-operation="img_att_1"]');
    expect(unifiedImg).not.toBeNull();
    expect(unifiedImg?.querySelector('img')?.getAttribute('src')).toBe('/api/v4/media/attachments/img_att_1/content');

    // Rust camelCase `projection.videos` renders enabled, clickable, with duration and size (not disabled / "0 frames").
    const videoCard = node.querySelector<HTMLButtonElement>('.msg-video-card');
    expect(videoCard).not.toBeNull();
    expect(videoCard?.disabled).toBe(false);
    expect(videoCard?.dataset.conversationAction).toBe('open-video');
    expect(videoCard?.querySelector('.msg-video-thumb img')?.getAttribute('src')).toBe(
      '/api/v4/media/attachments/vid_rust_1/preview',
    );
    const meta = videoCard?.querySelector('.msg-video-meta')?.textContent ?? '';
    expect(meta).toContain('0:12');
    expect(meta).toContain('4.0 MB');
    expect(meta).not.toContain('0 frames');
  });

  it('renders settled pre-tool narration blocks (terminal: false) in non-streaming mode so syntax highlighting and KaTeX run', () => {
    const observedCalls: Array<{ markdown: string; streaming?: boolean }> = [];
    const trackingPorts = {
      renderSafeMarkdownHtml: (markdown: string, opts?: { streaming?: boolean }) => {
        observedCalls.push({ markdown, streaming: opts?.streaming });
        return `<p>${markdown}</p>`;
      },
    } as unknown as ClassicConversationRendererPorts;

    const node = document.createElement('div');
    renderTextBlock(
      node,
      {
        blockId: 'text:attempt-1:llm-0',
        kind: 'text',
        identitySource: 'contract',
        source: {},
        markdown: 'Equation $E=mc^2$ and ```ts\nconst x = 1;\n```',
        displayMarkdown: 'Equation $E=mc^2$ and ```ts\nconst x = 1;\n```',
        displayMode: 'original',
        terminal: false,
        deliverable: false,
        resumable: false,
      } as unknown as Extract<ConversationBlockViewModel, { kind: 'text' }>,
      trackingPorts,
      {
        turnId: 'turn-1',
        actor: 'assistant',
        status: 'completed',
        source: { conversationId: 'conv-1', projection: {} },
      } as never,
    );
    expect(observedCalls.length).toBe(1);
    expect(observedCalls[0].streaming).toBeUndefined();
  });
});
