/** Markdown-capable plugin host: the full `PluginHostV1` for plugin pages.
 * Kept apart from `./ports` so API-only entries never import the parser
 * or sanitizer. Plugin pages keep the synchronous parse contract.
 */
import { DOMPurify, marked } from '../markdown-vendors';
import { createPluginApiHost, type PluginHostV1 } from './ports';

function parseMarkdown(source: string): string {
  const html = marked.parse(source, { async: false });
  if (typeof html !== 'string') throw new TypeError('The plugin Markdown parser must be synchronous');
  return html;
}

export function createPluginHost(document: Document): PluginHostV1 {
  return Object.freeze({
    ...createPluginApiHost(document),
    markdown: Object.freeze({
      parse: parseMarkdown,
      sanitize: (html: string) => DOMPurify.sanitize(html),
    }),
  });
}
