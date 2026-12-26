// @vitest-environment jsdom
import { afterEach, describe, expect, it } from 'vitest';
import { setCompletedMarkdownHtml, setStreamingMarkdownHtml } from './stable-dom';

function makeHost(): HTMLDivElement {
  const host = document.createElement('div');
  document.body.appendChild(host);
  return host;
}

afterEach(() => {
  document.body.replaceChildren();
});

describe('setStreamingMarkdownHtml O(delta) fast paths', () => {
  it.each(['', '<li>First</li>'])('keeps a focused link in a growing list item after "%s"', prefix => {
    const host = makeHost();
    const start = '<ul>' + prefix + '<li>Read <a href="#guide">the guide</a> for details';
    setStreamingMarkdownHtml(host, start + '</li></ul>');
    const link = host.querySelector('a')!;
    link.focus();
    const next = start + ' and <strong>examples</strong>.</li></ul>';
    setStreamingMarkdownHtml(host, next);
    expect(host.innerHTML).toBe(next);
    expect(document.activeElement).toBe(link);
    const revised = next.replace('#guide', '#appendix');
    setStreamingMarkdownHtml(host, revised);
    expect(host.innerHTML).toBe(revised);
    expect(link.isConnected).toBe(false);
  });

  it.each([
    ['streaming', setStreamingMarkdownHtml],
    ['settlement', setCompletedMarkdownHtml],
  ] as const)('keeps link focus and selected prose as a formatted paragraph grows during %s', (_, paint) => {
    const host = makeHost();
    const start = '<p>Read <a href="#guide">the guide</a> for details';
    setStreamingMarkdownHtml(host, start + '</p>');
    const link = host.querySelector('a')!;
    link.focus();
    const text = link.nextSibling!;
    const selection = document.getSelection()!;
    selection.setBaseAndExtent(text, 5, text, 12);

    const next = start + ' and <strong>examples</strong>.</p>\n<p>Next step</p>';
    paint(host, next);
    expect(host.innerHTML).toBe(next);
    expect(document.activeElement).toBe(link);
    expect(selection.toString()).toBe('details');
  });

  it('keeps selection through CJK emphasis formatting but replaces a revised link on replay', () => {
    const host = makeHost();
    const start = '<p>查看 <a href="#guide">指南</a> 中的详细说明、';
    setStreamingMarkdownHtml(host, start + '**</p>');
    const link = host.querySelector('a')!;
    const text = link.nextSibling!;
    const selection = document.getSelection()!;
    selection.setBaseAndExtent(text, 3, text, 7);

    // Markdown preparation adds a zero-width space when the first letter arrives.
    setStreamingMarkdownHtml(host, start + '\u200B**示例</p>');
    expect(selection.toString()).toBe('详细说明');
    const resolved = start + '\u200B<strong>示例</strong></p>';
    setStreamingMarkdownHtml(host, resolved);
    expect(host.innerHTML).toBe(resolved);
    expect(selection.toString()).toBe('详细说明');

    const revised = resolved.replace('#guide', '#appendix');
    setCompletedMarkdownHtml(host, revised);
    expect(host.innerHTML).toBe(revised);
    expect(link.isConnected).toBe(false);
  });

  it('appends into the existing <pre><code> Text node, preserves scrollLeft, and syncs code-long & line counts in place', () => {
    const host = makeHost();
    const header = (label: string, long = false) =>
      `<div class="code-header"><span>${label}</span>${
        long ? '<button class="code-collapse-btn" data-tofu-action="toggleCodeBlock(this)">Expand</button>' : ''
      }<button class="copy-btn" data-tofu-action="copyCode(this)">Copy</button></div>`;

    const lines1 = Array.from({ length: 14 }, (_, i) => `const line${i + 1} = ${i + 1};`).join('\n');
    const html1 = `<p>Intro</p><pre>${header('ts')}<code class="language-ts">${lines1}</code></pre>`;
    expect(setStreamingMarkdownHtml(host, html1)).toBe(true);

    const introP = host.querySelector('p')!;
    const pre = host.querySelector('pre')!;
    const code = pre.querySelector('code')!;
    const textNode = code.firstChild as Text;
    expect(textNode.nodeType).toBe(3);
    code.scrollLeft = 148;

    // Frame 2: grows to 15 lines (still short) — appends directly into the same Text node.
    const lines2 = `${lines1}\nconst line15 = 15;`;
    const html2 = `<p>Intro</p><pre>${header('ts')}<code class="language-ts">${lines2}</code></pre>`;
    expect(setStreamingMarkdownHtml(host, html2)).toBe(true);
    expect(host.querySelector('p')).toBe(introP);
    expect(host.querySelector('pre')).toBe(pre);
    expect(pre.querySelector('code')).toBe(code);
    expect(code.firstChild).toBe(textNode);
    expect(code.scrollLeft).toBe(148);
    expect(code.textContent).toBe(lines2);

    // Frame 3: crosses 16 lines -> code-long class, data-collapsed, header line count & Expand button sync in place.
    const lines3 = `${lines2}\nconst line16 = 16;`;
    const html3 = `<p>Intro</p><pre class="code-long" data-collapsed="true">${header('ts · 16 lines', true)}<code class="language-ts">${lines3}</code></pre>`;
    expect(setStreamingMarkdownHtml(host, html3)).toBe(true);
    expect(host.querySelector('pre')).toBe(pre);
    expect(pre.querySelector('code')).toBe(code);
    expect(code.firstChild).toBe(textNode);
    expect(code.scrollLeft).toBe(148);
    expect(pre.classList.contains('code-long')).toBe(true);
    expect(pre.dataset.collapsed).toBe('true');
    expect(pre.querySelector('.code-header span')?.textContent).toBe('ts · 16 lines');
    expect(pre.querySelector('.code-collapse-btn')).not.toBeNull();

    // Frame 4: grows to 17 lines -> preserves header element, code element, Text node, and scrollLeft.
    const headerBefore = pre.querySelector('.code-header')!;
    // The delegated toggleCodeBlock action changes the live DOM, not the Markdown.
    const toggle = headerBefore.querySelector<HTMLButtonElement>('.code-collapse-btn')!;
    toggle.focus();
    pre.dataset.collapsed = 'false';
    toggle.textContent = 'Collapse';
    const lines4 = `${lines3}\nconst line17 = 17;`;
    const html4 = `<p>Intro</p><pre class="code-long" data-collapsed="true">${header('ts · 17 lines', true)}<code class="language-ts">${lines4}</code></pre><p>After</p>`;
    expect(setStreamingMarkdownHtml(host, html4)).toBe(true);
    expect(pre.dataset.collapsed).toBe('false');
    expect(document.activeElement).toBe(toggle);
    expect(toggle.textContent).toBe('Collapse');
    expect(pre.querySelector('.code-header')).toBe(headerBefore);
    expect(pre.querySelector('.code-header span')?.textContent).toBe('ts · 17 lines');
    expect(code.firstChild).toBe(textNode);
    expect(code.scrollLeft).toBe(148);
    expect(host.lastElementChild?.tagName).toBe('P');
    expect(host.lastElementChild?.textContent).toBe('After');
  });

  it('creates a Text node when an initially empty <pre><code> begins receiving tokens', () => {
    const host = makeHost();
    const html1 = '<pre><div class="code-header"><span>rs</span><button class="copy-btn">Copy</button></div><code class="language-rs"></code></pre>';
    setStreamingMarkdownHtml(host, html1);
    const pre = host.querySelector('pre')!;
    const code = pre.querySelector('code')!;
    code.scrollLeft = 42;

    const html2 = '<pre><div class="code-header"><span>rs</span><button class="copy-btn">Copy</button></div><code class="language-rs">fn main() {</code></pre>';
    setStreamingMarkdownHtml(host, html2);
    expect(host.querySelector('pre')).toBe(pre);
    expect(pre.querySelector('code')).toBe(code);
    expect(code.scrollLeft).toBe(42);
    const createdText = code.firstChild as Text;
    expect(createdText.data).toBe('fn main() {');

    const html3 = '<pre><div class="code-header"><span>rs</span><button class="copy-btn">Copy</button></div><code class="language-rs">fn main() {}</code></pre>';
    setStreamingMarkdownHtml(host, html3);
    expect(code.firstChild).toBe(createdText);
    expect(createdText.data).toBe('fn main() {}');
  });

  it('falls back cleanly when hljs syntax spans arrive on completion or language changes', () => {
    const host = makeHost();
    setStreamingMarkdownHtml(
      host,
      '<pre><div class="code-header"><span>js</span><button class="copy-btn">Copy</button></div><code class="language-js">const x = 1;</code></pre>',
    );
    const highlighted = '<pre><div class="code-header"><span>js</span><button class="copy-btn">Copy</button></div><code class="language-js hljs"><span class="hljs-keyword">const</span> x = 1;</code></pre>';
    expect(setCompletedMarkdownHtml(host, highlighted)).toBe(true);
    expect(host.querySelector('.hljs-keyword')?.textContent).toBe('const');
  });

  it('keeps an expanded fence focused through highlighting but resets it for replacement code', () => {
    const host = makeHost();
    const fence = (code: string, count = 16) =>
      `<pre class="code-long" data-collapsed="true"><div class="code-header"><span>js · ${count} lines</span>`
      + '<button class="code-collapse-btn" data-tofu-action="toggleCodeBlock(this)">Expand</button></div>'
      + code + '</pre>';
    const lines = 'const a = 1;\n'.repeat(16);
    setStreamingMarkdownHtml(host, '<p>Example</p>' + fence(`<code class="language-js">${lines}</code>`));
    const pre = host.querySelector('pre')!;
    const code = pre.querySelector('code')!;
    code.scrollLeft = 120;
    const toggle = pre.querySelector('button')!;
    toggle.focus();
    pre.dataset.collapsed = 'false';
    toggle.textContent = 'Collapse';

    // The last line and final highlighting can arrive in a single paint.
    const complete = lines + 'const last = 2;\n';
    const highlighted = complete.replaceAll('const', '<span class="hljs-keyword">const</span>');
    const final = '<p>Full example</p>'
      + fence(`<code class="language-js hljs">${highlighted}</code>`, 17) + '<p>Done.</p>';
    setCompletedMarkdownHtml(host, final);
    expect(host.querySelector('pre')).toBe(pre);
    expect(pre.dataset.collapsed).toBe('false');
    expect(document.activeElement).toBe(toggle);
    expect(pre.querySelector('code')).toBe(code);
    expect(code.scrollLeft).toBe(120);
    expect(code.querySelectorAll('.hljs-keyword')).toHaveLength(17);
    expect(host.firstElementChild?.textContent).toBe('Full example');
    expect(host.lastElementChild?.textContent).toBe('Done.');
    expect(setCompletedMarkdownHtml(host, final)).toBe(false);

    setCompletedMarkdownHtml(host, final.replaceAll('a = 1', 'b = 2'));
    expect(host.querySelector('pre')?.dataset.collapsed).toBe('true');
    expect(host.querySelector('code')?.textContent).toBe(complete.replaceAll('a = 1', 'b = 2'));
  });

  it('preserves unchanged leading <li> nodes and patches growing <ul>/<ol> items in place', () => {
    const host = makeHost();
    const html1 = '<p>Steps</p><ul>\n<li>Alpha</li>\n<li>Beta</li>\n<li>Gam</li>\n</ul>\n';
    expect(setStreamingMarkdownHtml(host, html1)).toBe(true);

    const ul = host.querySelector('ul')!;
    const [li0, li1, li2] = Array.from(ul.querySelectorAll('li'));
    const li2Text = li2.firstChild as Text;

    // Frame 2: third item grows and a fourth item arrives; leading items & third item's Text node survive.
    const html2 = '<p>Steps</p><ul>\n<li>Alpha</li>\n<li>Beta</li>\n<li>Gamma</li>\n<li>Delta</li>\n</ul>\n';
    expect(setStreamingMarkdownHtml(host, html2)).toBe(true);
    const itemsAfter2 = Array.from(ul.querySelectorAll('li'));
    expect(host.querySelector('ul')).toBe(ul);
    expect(itemsAfter2).toHaveLength(4);
    expect(itemsAfter2[0]).toBe(li0);
    expect(itemsAfter2[1]).toBe(li1);
    expect(itemsAfter2[2]).toBe(li2);
    expect(li2.firstChild).toBe(li2Text);
    expect(li2.textContent).toBe('Gamma');
    expect(itemsAfter2[3].textContent).toBe('Delta');

    // Frame 3: fourth item transitions to rich inline markup (<strong>) while leading 3 <li> nodes still survive.
    const li3Before = itemsAfter2[3];
    const html3 = '<p>Steps</p><ul>\n<li>Alpha</li>\n<li>Beta</li>\n<li>Gamma</li>\n<li><strong>Delta</strong> done</li>\n</ul>\n';
    expect(setStreamingMarkdownHtml(host, html3)).toBe(true);
    const itemsAfter3 = Array.from(ul.querySelectorAll('li'));
    expect(itemsAfter3[0]).toBe(li0);
    expect(itemsAfter3[1]).toBe(li1);
    expect(itemsAfter3[2]).toBe(li2);
    expect(itemsAfter3[3]).not.toBe(li3Before);
    expect(itemsAfter3[3].querySelector('strong')?.textContent).toBe('Delta');
  });

  it.each(['ol', 'ul'])('keeps a focused earlier item when a %s settles with more text', tag => {
    const host = makeHost();
    const start = `<${tag}><li><a href="#guide">Guide</a></li>\n<li>Tw`;
    setStreamingMarkdownHtml(host, start + `</li></${tag}>`);
    const link = host.querySelector('a')!;
    link.focus();
    const completed = start + `o</li></${tag}>\n<p>Summary</p>`;
    setCompletedMarkdownHtml(host, completed);
    expect(host.innerHTML).toBe(completed);
    expect(document.activeElement).toBe(link);
    setCompletedMarkdownHtml(host, completed.replace('#guide', '#other'));
    expect(link.isConnected).toBe(false);
  });

  it('supports ordered <ol> list streaming with trailing block arrival', () => {
    const host = makeHost();
    setStreamingMarkdownHtml(host, '<ol>\n<li>One</li>\n<li>Tw</li>\n</ol>\n');
    const ol = host.querySelector('ol')!;
    const [first, second] = Array.from(ol.querySelectorAll('li'));

    setStreamingMarkdownHtml(host, '<ol>\n<li>One</li>\n<li>Two</li>\n</ol>\n<p>Summary</p>');
    expect(host.querySelector('ol')).toBe(ol);
    expect(ol.children[0]).toBe(first);
    expect(ol.children[1]).toBe(second);
    expect(second.textContent).toBe('Two');
    expect(host.lastElementChild?.textContent).toBe('Summary');
  });

  it.each([
    ['first row', '', setStreamingMarkdownHtml],
    ['later row', '<tr><td>First</td></tr>\n', setStreamingMarkdownHtml],
    ['settlement', '<tr><td>First</td></tr>\n', setCompletedMarkdownHtml],
  ] as const)('preserves focus, selection and horizontal scroll in a growing table (%s)', (_, prefix, paint) => {
    const host = makeHost();
    const table = (suffix: string) => '<div class="md-table-wrapper"><table><tbody>' + prefix
      + '<tr><td align="right"><a href="#guide">指南</a> 详细说明' + suffix + '</td></tr>\n</tbody></table></div>';
    setStreamingMarkdownHtml(host, table('**'));
    const wrapper = host.firstElementChild!;
    const link = host.querySelector('a')!;
    link.focus();
    const text = link.nextSibling!;
    const selection = document.getSelection()!;
    selection.setBaseAndExtent(text, 1, text, 5);
    wrapper.scrollLeft = 96;

    const next = table('<strong>示例</strong>') + '<p>Done</p>';
    paint(host, next);
    expect(host.innerHTML).toBe(next);
    expect(host.firstElementChild).toBe(wrapper);
    expect(wrapper.scrollLeft).toBe(96);
    expect(document.activeElement).toBe(link);
    expect(selection.toString()).toBe('详细说明');

    setCompletedMarkdownHtml(host, next.replace('Done', 'Done.'));
    expect(document.activeElement).toBe(link);
    expect(selection.toString()).toBe('详细说明');
  });

  it('replaces revised table links and applies changed table sections on replay', () => {
    const host = makeHost();
    const table = '<table><thead><tr><th>Guide</th></tr></thead>'
      + '<tbody><tr><td>Read <a href="#a">more</a></td></tr></tbody></table>';
    setStreamingMarkdownHtml(host, table);
    const link = host.querySelector('a')!;
    const revised = table.replace('#a', '#b');
    setCompletedMarkdownHtml(host, revised);
    expect(link.isConnected).toBe(false);
    expect(host.innerHTML).toBe(revised);

    const replaced = revised.replace('Guide', 'Index').replace('<tbody>', '<tbody class="index">');
    setCompletedMarkdownHtml(host, replaced);
    expect(host.innerHTML).toBe(replaced);
  });

  it('keeps both row groups when a replay appends a second table body', () => {
    const host = makeHost();
    const first = '<table><tbody><tr><td>First</td></tr></tbody>';
    setStreamingMarkdownHtml(host, first + '</table>');
    const next = first + '<tbody><tr><td>Second</td></tr></tbody></table>';
    setStreamingMarkdownHtml(host, next);
    expect(host.innerHTML).toBe(next);
  });

  it('preserves .md-table-wrapper scrollLeft, <table>, <thead>, and leading <tr> nodes while streaming GFM tables', () => {
    const host = makeHost();
    const wrap = (bodyRows: string, suffix = '') =>
      `<p>Metrics</p><div class="md-table-wrapper"><div class="table-header"><span>table</span><button class="copy-btn" data-tofu-action="copyTableMarkdown(this)">Copy</button></div><table><thead><tr><th>Name</th><th>Value</th></tr></thead><tbody>${bodyRows}</tbody></table></div>${suffix}`;

    const html1 = wrap('<tr><td>CPU</td><td>12%</td></tr><tr><td>Mem</td><td>4</td></tr>');
    expect(setStreamingMarkdownHtml(host, html1)).toBe(true);
    const wrapper = host.querySelector<HTMLElement>('.md-table-wrapper')!;
    const table = wrapper.querySelector('table')!;
    const thead = table.querySelector('thead')!;
    const tbody = table.querySelector('tbody')!;
    const [row0, row1] = Array.from(tbody.querySelectorAll('tr'));
    const row1ValCell = row1.children[1];
    const row1ValText = row1ValCell.firstChild as Text;
    wrapper.scrollLeft = 96;

    // Frame 2: second row's value cell grows and a third row arrives.
    const html2 = wrap('<tr><td>CPU</td><td>12%</td></tr><tr><td>Mem</td><td>4.2 GB</td></tr><tr><td>Disk</td><td>18 GB</td></tr>');
    expect(setStreamingMarkdownHtml(host, html2)).toBe(true);
    expect(host.querySelector('.md-table-wrapper')).toBe(wrapper);
    expect(wrapper.scrollLeft).toBe(96);
    expect(wrapper.querySelector('table')).toBe(table);
    expect(table.querySelector('thead')).toBe(thead);
    expect(tbody.children).toHaveLength(3);
    expect(tbody.children[0]).toBe(row0);
    expect(tbody.children[1]).toBe(row1);
    expect(row1.children[1]).toBe(row1ValCell);
    expect(row1ValCell.firstChild).toBe(row1ValText);
    expect(row1ValCell.textContent).toBe('4.2 GB');
    expect(tbody.children[2].textContent).toBe('Disk18 GB');

    // Frame 3: fourth row arrives plus a trailing paragraph after the table.
    const row2 = tbody.children[2];
    const html3 = wrap(
      '<tr><td>CPU</td><td>12%</td></tr><tr><td>Mem</td><td>4.2 GB</td></tr><tr><td>Disk</td><td>18 GB</td></tr><tr><td>Net</td><td>1 Gbps</td></tr>',
      '<p>Done</p>',
    );
    expect(setStreamingMarkdownHtml(host, html3)).toBe(true);
    expect(host.querySelector('.md-table-wrapper')).toBe(wrapper);
    expect(wrapper.scrollLeft).toBe(96);
    expect(table.querySelector('thead')).toBe(thead);
    expect(tbody.children[0]).toBe(row0);
    expect(tbody.children[1]).toBe(row1);
    expect(tbody.children[2]).toBe(row2);
    expect(tbody.children[3].textContent).toBe('Net1 Gbps');
    expect(host.lastElementChild?.tagName).toBe('P');
    expect(host.lastElementChild?.textContent).toBe('Done');
  });

  it('supports streaming bare <table> elements and HTML entities in O(delta) <pre> appends', () => {
    const host = makeHost();
    setStreamingMarkdownHtml(host, '<table><thead><tr><th>K</th></tr></thead><tbody><tr><td>a</td></tr></tbody></table>');
    const table = host.querySelector('table')!;
    const thead = table.querySelector('thead')!;
    const tr0 = table.querySelector('tbody tr')!;
    setStreamingMarkdownHtml(host, '<table><thead><tr><th>K</th></tr></thead><tbody><tr><td>a</td></tr><tr><td>b</td></tr></tbody></table>');
    expect(host.querySelector('table')).toBe(table);
    expect(table.querySelector('thead')).toBe(thead);
    expect(table.querySelectorAll('tbody tr')[0]).toBe(tr0);
    expect(table.querySelectorAll('tbody tr')[1].textContent).toBe('b');

    const codeHost = makeHost();
    setStreamingMarkdownHtml(
      codeHost,
      '<pre><div class="code-header"><span>ts</span><button class="copy-btn">Copy</button></div><code class="language-ts">if (a</code></pre>\n',
    );
    const pre = codeHost.querySelector('pre')!;
    const code = pre.querySelector('code')!;
    const textNode = code.firstChild as Text;
    setStreamingMarkdownHtml(
      codeHost,
      '<pre><div class="code-header"><span>ts</span><button class="copy-btn">Copy</button></div><code class="language-ts">if (a &lt; b &amp;&amp; c &gt; 0)</code></pre>\n',
    );
    expect(codeHost.querySelector('pre')).toBe(pre);
    expect(code.firstChild).toBe(textNode);
    expect(code.textContent).toBe('if (a < b && c > 0)');
  });

  it('retains post-paint enriched prefix blocks and subsequent siblings across completion updates', () => {
    const host = makeHost();
    setStreamingMarkdownHtml(
      host,
      '<p>Intro with [S1]</p><pre class="code-long" data-collapsed="true"><code>const x = 1;</code></pre><p>Tail</p>',
    );
    const intro = host.children[0] as HTMLElement;
    const pre = host.children[1] as HTMLElement;
    // Simulate post-paint in-place DOM mutations (citation chip + user expanding code block + hljs span)
    intro.innerHTML = 'Intro with <button class="cite-chip">1</button>';
    pre.setAttribute('data-collapsed', 'false');
    pre.querySelector('code')!.innerHTML = '<span class="hljs-keyword">const</span> x = 1;';

    // Now final paragraph updates on completion; earlier enriched nodes MUST survive untouched!
    setCompletedMarkdownHtml(
      host,
      '<p>Intro with [S1]</p><pre class="code-long" data-collapsed="true"><code>const x = 1;</code></pre><p>Tail settled.</p>',
    );
    expect(host.children[0]).toBe(intro);
    expect(intro.querySelector('button.cite-chip')).not.toBeNull();
    expect(host.children[1]).toBe(pre);
    expect(pre.getAttribute('data-collapsed')).toBe('false');
    expect(pre.querySelector('.hljs-keyword')).not.toBeNull();
    expect(host.children[2].textContent).toBe('Tail settled.');
  });
});
