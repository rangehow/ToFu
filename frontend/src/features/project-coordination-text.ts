/** Plain-text DOM element leaf shared across project coordination views. */
export const coordinationText = (content: string, tag = 'p'): HTMLElement => {
  const node = document.createElement(tag); node.textContent = content; return node;
};
