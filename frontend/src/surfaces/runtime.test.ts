// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import { defineSurface, getMountedSurfaces, html, inspectSurfaceTree } from './index';

describe('declarative surface runtime (lit-html)', () => {
  it('stamps provenance, patches fine-grained DOM while preserving input identity, and disposes cleanly', () => {
    const host = document.createElement('div');
    document.body.appendChild(host);

    const onAction = vi.fn();
    const DemoSurface = defineSurface<{ title: string; count: number }, { onAction(): void }>({
      id: 'demo-card',
      owner: 'frontend/src/surfaces/demo/index.ts',
      render(props, ports) {
        return html`
          <section data-part="card">
            <h2 data-part="title">${props.title}</h2>
            <input data-part="draft" type="text" />
            <button data-part="cta" type="button" @click=${() => ports.onAction()}>
              Count: ${props.count}
            </button>
          </section>
        `;
      },
    });

    const handle = DemoSurface.mount(host, { title: 'Hello', count: 1 }, { onAction });
    expect(host.getAttribute('data-surface')).toBe('demo-card');
    expect(host.getAttribute('data-surface-owner')).toBe('frontend/src/surfaces/demo/index.ts');
    expect(getMountedSurfaces().some(entry => entry.id === 'demo-card')).toBe(true);

    const tree = inspectSurfaceTree(document);
    const snap = tree.find(s => s.id === 'demo-card');
    expect(snap?.parts).toEqual(['card', 'title', 'draft', 'cta']);

    const inputBefore = host.querySelector('input') as HTMLInputElement;
    inputBefore.value = 'user typing';
    inputBefore.focus();

    handle.update({ title: 'Updated', count: 2 });
    const inputAfter = host.querySelector('input') as HTMLInputElement;
    // lit-html patches only text bindings, keeping the exact input node & draft intact
    expect(inputAfter).toBe(inputBefore);
    expect(inputAfter.value).toBe('user typing');
    expect(host.querySelector('[data-part="title"]')?.textContent).toBe('Updated');

    (host.querySelector('[data-part="cta"]') as HTMLButtonElement).click();
    expect(onAction).toHaveBeenCalledTimes(1);

    handle.dispose();
    expect(host.getAttribute('data-surface')).toBeNull();
    expect(getMountedSurfaces().some(entry => entry.id === 'demo-card')).toBe(false);
    expect(host.querySelector('[data-part="card"]')).toBeNull();

    host.remove();
  });
});
