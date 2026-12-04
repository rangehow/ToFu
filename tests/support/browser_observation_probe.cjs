/* Exercise the worker command with a fresh page realm per Chrome injection. */
'use strict';

module.exports = async function browserObservationProbe({context, chrome, vm}) {
  const location = new URL('https://example.test/rendered');
  let injections = 0;
  let tabReads = 0;
  function element(tagName, {text = '', attributes = {}, value, top = 20, hidden = false} = {}) {
    return {
      tagName, innerText: text, type: attributes.type, value, hidden,
      getAttribute: name => attributes[name] ?? null,
      setAttribute: (name, entry) => { attributes[name] = entry; },
      matches: () => false,
      getBoundingClientRect: () => ({
        x: 20, y: top, left: 20, top, right: 100, bottom: top + 20, width: 80, height: 20,
      }),
    };
  }
  const heading = element('H1', {text: 'Project'});
  const controls = [
    element('INPUT', {attributes: {type: 'password', 'aria-labelledby': 'account'}, value: 'PRIVATE_INPUT'}),
    element('TEXTAREA', {text: 'PRIVATE_INITIAL_TEXT', value: 'PRIVATE_EDITED_TEXT'}),
    element('BUTTON', {text: 'Save'}),
    element('BUTTON', {text: 'Offscreen', top: 950}),
    element('BUTTON', {text: 'Hidden', hidden: true}),
  ];
  const document = {
    title: 'Rendered page',
    getElementById: id => id === 'account' ? {innerText: 'Account'} : null,
    querySelectorAll: selector => selector.includes('h1') ? [heading, ...controls] : controls,
  };
  chrome.tabs.get = async (id) => {
    tabReads++;
    return {id, url: 'https://example.test/previous', title: 'Previous page', status: 'complete'};
  };
  chrome.scripting.executeScript = async ({func, args}) => {
    injections++;
    const realm = vm.createContext({location, document, args, crypto: context.crypto,
      innerWidth: 1200, innerHeight: 800,
      getComputedStyle: el => ({display: el.hidden ? 'none' : 'block', visibility: 'visible', opacity: '1'}),
    });
    const result = vm.runInContext('(' + func.toString() + ')(...args)', realm);
    return [{frameId: 0, documentId: 'document-1', result}];
  };
  async function snapshot(options) {
    context.snapshotParams = {tabId: 7, ...options};
    return vm.runInContext("executeCommand('page_snapshot', snapshotParams)", context);
  }

  const compact = await snapshot({format: 'compact'});
  const full = await snapshot({format: 'compact', scope: 'document'});
  const limited = await snapshot({format: 'compact', maxElements: 1});
  const detailed = await snapshot({});
  const costs = {injections, tabReads};
  location.href = 'https://outside.test/private';
  const mismatchedOrigin = await snapshot({format: 'compact'}).catch(error => error.message);
  return {compact, full, limited, detailed, mismatchedOrigin, ...costs};
};
