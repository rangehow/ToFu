/** Shared declarative `lit-html` rendering boundary for Cinema Director, Video Theater & Slide Studio. */
import "./lit-document-shim";
import { html, nothing, render, type RootPart, type TemplateResult } from "lit-html";
import { keyed } from "lit-html/directives/keyed.js";
import { live } from "lit-html/directives/live.js";
import { repeat } from "lit-html/directives/repeat.js";

export { html, keyed, live, nothing, repeat, type TemplateResult };

type LitHost = HTMLElement & { _$litPart$?: RootPart };

export function safeLitRender(template: TemplateResult | typeof nothing, container: HTMLElement): void {
  const host = container as LitHost;
  const part = host._$litPart$;
  if (part && part.startNode?.parentNode !== container) {
    delete host._$litPart$;
  }
  if (!host._$litPart$ && container.childNodes.length > 0) {
    container.replaceChildren();
  }
  render(template, container, { creationScope: container.ownerDocument });
}
