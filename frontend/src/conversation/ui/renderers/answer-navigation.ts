/** Answer toolbar and heading navigation. Uses the existing Markdown DOM;
 * retains reader focus across streaming/replay and owns no transcript state.
 * Entry: updateAnswerNavigation. Dependencies: shared buttons and copy ports. */
import { createButton } from '../../../ui';
import type { ClassicConversationRendererPorts } from './ports';
import { textFor } from './localized-copy';

export function updateAnswerNavigation(
  toolbar: HTMLElement,
  body: HTMLElement,
  ports: ClassicConversationRendererPorts,
  layout: 'plain' | 'rich' = 'plain',
): void {
  let title = toolbar.querySelector<HTMLElement>(':scope > .conversation-answer-title');
  if (!title) {
    title = toolbar.ownerDocument.createElement('span');
    title.className = 'conversation-answer-title';
    toolbar.prepend(title);
  }
  title.textContent = textFor(ports, 'conversation.answer', 'Answer');
  // Rich Markdown wraps each prose run in a sibling div beside the cards.
  // Only direct prose headings belong here, including when resolving a click.
  const prose = layout === 'rich' ? ':scope > div:not(.rich-response, .rich-pending)' : ':scope';
  const headingSelector = `${prose} > :is(h1, h2, h3)`;
  const headings = Array.from(body.querySelectorAll<HTMLElement>(headingSelector)).slice(0, 32);
  let outline = toolbar.querySelector<HTMLDetailsElement>(':scope > .conversation-answer-outline');
  if (headings.length < 3) { outline?.remove(); return; }
  if (!outline) {
    outline = toolbar.ownerDocument.createElement('details');
    outline.className = 'conversation-answer-outline';
    const summary = toolbar.ownerDocument.createElement('summary');
    const nav = toolbar.ownerDocument.createElement('nav');
    outline.append(summary, nav); toolbar.append(outline);
    const disclosure = outline;
    disclosure.addEventListener('keydown', event => {
      if (event.defaultPrevented || event.isComposing || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
      if (event.key === 'Escape' && disclosure.open) {
        event.preventDefault(); event.stopPropagation(); disclosure.open = false; summary.focus();
        return;
      }
      // Read the current siblings so a replay that changes the list needs no new listener.
      const current = event.target as HTMLElement;
      if (current !== summary && current.parentElement !== nav) return;
      let next: Element | null;
      switch (event.key) {
        case 'ArrowDown': next = current === summary ? nav.firstElementChild : current.nextElementSibling ?? nav.firstElementChild; break;
        case 'ArrowUp': next = current === summary ? nav.lastElementChild : current.previousElementSibling ?? nav.lastElementChild; break;
        case 'Home': next = disclosure.open ? nav.firstElementChild : null; break;
        case 'End': next = disclosure.open ? nav.lastElementChild : null; break;
        default: return;
      }
      if (!next) return;
      event.preventDefault();
      event.stopPropagation();
      disclosure.open = true;
      (next as HTMLButtonElement).focus();
    });
  }
  const label = textFor(ports, 'conversation.answerOutline', 'On this page');
  outline.querySelector('summary')!.textContent = label;
  const nav = outline.querySelector('nav')!;
  nav.setAttribute('aria-label', label);
  // Reconcile by index. A heading's text can grow while its button is focused.
  headings.forEach((heading, index) => {
    let button = nav.children[index] as HTMLButtonElement | undefined;
    if (!button) {
      button = createButton({ label: '', variant: 'ghost', size: 'sm', wrap: true }, toolbar.ownerDocument);
      nav.append(button);
    }
    button.textContent = heading.textContent || label;
    button.onclick = () => {
      const target = body.querySelectorAll<HTMLElement>(headingSelector)[index];
      if (!target) return;
      outline!.open = false;
      target.tabIndex = -1;
      target.focus({ preventScroll: true });
      target.scrollIntoView({ block: 'start', behavior: 'auto' });
    };
  });
  while (nav.children.length > headings.length) nav.lastElementChild!.remove();
}
