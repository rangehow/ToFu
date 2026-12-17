// @vitest-environment jsdom
import { expect, it, onTestFinished, vi } from 'vitest';
import {
  openTurnInlineEditor,
  type TurnInlineEditorImage,
  type TurnInlineEditorOptions,
} from './turn-inline-editor';

function editImages(options: Partial<TurnInlineEditorOptions> = {}) {
  const turn = document.createElement('article');
  turn.innerHTML = '<div data-conversation-part="turn-content"><div data-conversation-part="turn-blocks"></div></div>';
  document.body.append(turn);
  const session = openTurnInlineEditor({
    conversationId: 'conv',
    turnId: 'input',
    text: 'Draft',
    existingImages: ['a', 'b', 'c'].map(id => ({ payload: { id }, preview: `/${id}.png` })),
    findTurnNode: () => turn,
    onSubmit: () => false,
    ...options,
  })!;
  onTestFinished(() => {
    session.close();
    turn.remove();
  });
  return {
    textarea: turn.querySelector('textarea')!,
    previews: () => turn.querySelectorAll<HTMLButtonElement>('.turn-inline-editor-chip-open'),
    removals: () => turn.querySelectorAll<HTMLButtonElement>('.turn-inline-editor-chip-remove'),
    save: turn.querySelector<HTMLButtonElement>('.turn-inline-editor-btn--save')!,
  };
}

it('moves from a removed image to the next preview, then the previous preview, then the draft', () => {
  const { textarea, previews, removals } = editImages();
  const [first, , last] = previews();
  textarea.setSelectionRange(1, 3);
  removals()[1].focus();
  removals()[1].click();
  expect(document.activeElement).toBe(last);
  removals()[1].focus();
  removals()[1].click();
  expect(document.activeElement).toBe(first);
  expect(first.hasAttribute('aria-keyshortcuts')).toBe(false);
  removals()[0].focus();
  removals()[0].click();
  expect(document.activeElement).toBe(textarea);
  expect([textarea.selectionStart, textarea.selectionEnd]).toEqual([1, 3]);
});

it('distinguishes localized actions and moves between like buttons without activating them', () => {
  const labels: Record<string, string> = {
    'common.remove': '移除', 'markdown.previewImage': '放大图片', 'queue.attachment': '附件',
  };
  const { previews, removals } = editImages({ translate: key => labels[key] ?? key });
  const press = (key: string, init: KeyboardEventInit = {}) => {
    const event = new KeyboardEvent('keydown', { key, bubbles: true, cancelable: true, ...init });
    document.activeElement!.dispatchEvent(event);
    return event.defaultPrevented;
  };
  previews()[0].focus();
  expect(previews()[0].getAttribute('aria-keyshortcuts')).toBe('ArrowLeft ArrowRight');
  expect(press('ArrowRight')).toBe(true);
  expect(document.activeElement).toBe(previews()[1]);
  expect(document.activeElement?.getAttribute('aria-label')).toBe('放大图片 · 附件 2');
  expect(press('ArrowLeft', { altKey: true })).toBe(false);
  expect(press('Tab')).toBe(false);
  expect(document.activeElement).toBe(previews()[1]);
  removals()[2].focus();
  expect(press('ArrowLeft')).toBe(true);
  expect(document.activeElement).toBe(removals()[1]);
  expect(document.activeElement?.getAttribute('aria-label')).toBe('移除 · 附件 2');
  removals()[1].click();
  expect(previews()[1].dataset.previewSrc).toBe('/c.png');
  expect(removals()[1].getAttribute('aria-label')).toBe('移除 · 附件 2');
});

function pasteImage() {
  let finish!: (image: TurnInlineEditorImage) => void;
  const upload = new Promise<TurnInlineEditorImage>(resolve => { finish = resolve; });
  const onSubmit = vi.fn(() => false);
  const editor = editImages({ onImageAttach: () => upload, onSubmit });
  const file = new File(['image'], 'image.png', { type: 'image/png' });
  editor.textarea.dispatchEvent(Object.assign(new Event('paste', { cancelable: true }), {
    clipboardData: { items: [{ type: file.type, getAsFile: () => file }] },
  }));
  return {
    ...editor,
    onSubmit,
    async complete() {
      finish({ payload: { id: 'd' }, preview: '/d.png' });
      await upload;
    },
  };
}

it('retains focus across upload completion and saves the remaining images in order', async () => {
  const { textarea, previews, removals, save, onSubmit, complete } = pasteImage();
  const first = previews()[0];
  expect(save.disabled).toBe(true);
  const pendingRemove = removals()[3];
  pendingRemove.focus();
  await complete();
  expect(document.activeElement).toBe(pendingRemove);
  expect(previews()[0]).toBe(first);
  expect(previews()[3].dataset.previewSrc).toBe('/d.png');
  textarea.focus();
  removals()[1].click();
  expect(document.activeElement).toBe(textarea);
  save.click();
  expect(pendingRemove.disabled).toBe(true);
  expect(onSubmit).toHaveBeenCalledWith({
    text: 'Draft', resend: false, images: [{ id: 'a' }, { id: 'c' }, { id: 'd' }],
  });
  await Promise.resolve();
  expect(removals()[2]).toBe(pendingRemove);
  expect(pendingRemove.disabled).toBe(false);
});

it('ignores a late upload after removal and keeps the new focus target', async () => {
  const { previews, removals, save, complete } = pasteImage();
  const last = previews()[2];
  removals()[3].focus();
  removals()[3].click();
  expect(document.activeElement).toBe(last);
  expect(save.disabled).toBe(false);
  await complete();
  expect(document.activeElement).toBe(last);
  expect(removals()).toHaveLength(3);
});

it('keeps the draft if Escape is pressed during a failed submission', async () => {
  const onCancel = vi.fn();
  const { textarea, save } = editImages({ onCancel });
  textarea.value = 'Unsaved changes';
  const escape = () => textarea.dispatchEvent(new KeyboardEvent('keydown', {
    key: 'Escape', bubbles: true, cancelable: true,
  }));
  save.click();
  expect(textarea.readOnly).toBe(true);
  expect(escape()).toBe(false);
  await Promise.resolve();
  expect(onCancel).not.toHaveBeenCalled();
  expect(textarea.isConnected).toBe(true);
  expect(textarea.readOnly).toBe(false);
  expect(textarea.value).toBe('Unsaved changes');
  escape();
  expect(onCancel).toHaveBeenCalledOnce();
  expect(textarea.isConnected).toBe(false);
});
