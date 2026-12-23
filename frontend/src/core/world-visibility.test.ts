// @vitest-environment jsdom
import { describe, expect, it } from 'vitest';
import { isHiddenByWorldWorkspace } from './world-visibility';

function makeDom(hash = '') {
  const doc = document.implementation.createHTMLDocument('world-visibility');
  doc.body.innerHTML = '<div class="chat-wrapper"></div><div id="worldPageContainer"><div class="world-inner"></div></div>';
  Object.defineProperty(doc, 'defaultView', {
    configurable: true,
    value: { location: { hash } },
  });
  return doc;
}

describe('isHiddenByWorldWorkspace', () => {
  it('returns false when document or body is absent', () => {
    expect(isHiddenByWorldWorkspace(null, null)).toBe(false);
    expect(isHiddenByWorldWorkspace(undefined, null)).toBe(false);
    const fakeDoc = { body: null } as unknown as Document;
    expect(isHiddenByWorldWorkspace(null, fakeDoc)).toBe(false);
  });

  it('returns false when conversationDock is chat even in world workspace', () => {
    const doc = makeDom('#/world');
    doc.body.dataset.workspace = 'world';
    doc.body.dataset.conversationDock = 'chat';
    const chat = doc.querySelector<HTMLElement>('.chat-wrapper')!;
    expect(isHiddenByWorldWorkspace(chat, doc)).toBe(false);
  });

  it('returns false for elements inside #worldPageContainer', () => {
    const doc = makeDom('#/world');
    doc.body.dataset.workspace = 'world';
    const worldInner = doc.querySelector<HTMLElement>('.world-inner')!;
    expect(isHiddenByWorldWorkspace(worldInner, doc)).toBe(false);
  });

  it('uses body.dataset.workspace when explicitly set', () => {
    const doc = makeDom('#/world');
    doc.documentElement.dataset.landing = 'world';
    const chat = doc.querySelector<HTMLElement>('.chat-wrapper')!;

    doc.body.dataset.workspace = 'world';
    expect(isHiddenByWorldWorkspace(chat)).toBe(true);

    doc.body.dataset.workspace = 'chat';
    expect(isHiddenByWorldWorkspace(chat)).toBe(false);
  });

  it('falls back to documentElement.dataset.landing and hash routes', () => {
    const doc = makeDom('#/chat');
    const chat = doc.querySelector<HTMLElement>('.chat-wrapper')!;
    expect(isHiddenByWorldWorkspace(chat)).toBe(false);

    doc.documentElement.dataset.landing = 'world';
    expect(isHiddenByWorldWorkspace(chat)).toBe(true);

    delete doc.documentElement.dataset.landing;
    expect(isHiddenByWorldWorkspace(chat)).toBe(false);

    const worldHashDoc = makeDom('#/world');
    expect(isHiddenByWorldWorkspace(worldHashDoc.querySelector<HTMLElement>('.chat-wrapper')!)).toBe(true);

    const worldSubDoc = makeDom('#/world/team');
    expect(isHiddenByWorldWorkspace(worldSubDoc.querySelector<HTMLElement>('.chat-wrapper')!)).toBe(true);

    const otherHashDoc = makeDom('#/worldwide');
    expect(isHiddenByWorldWorkspace(otherHashDoc.querySelector<HTMLElement>('.chat-wrapper')!)).toBe(false);
  });
});
