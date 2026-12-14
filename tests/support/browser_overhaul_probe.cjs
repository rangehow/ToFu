/* Behavioral probes for the v5.9.5 browser overhaul:
 * - Zero DOM pollution (isolated-world WeakMap/Map ref registry, no data-tofu-ref writes)
 * - SoM overlay auto-cleanup after screenshot_tab
 * - page_execute expression + statement + Promise + CDP CSP bypass + compile/runtime phases
 * - chrome.tabs.onCreated automation tab inheritance + session restore race safety
 * - wait_for_element conditions (visible, hidden, attached, detached, clickable)
 * - page_check, resolve_download_url, download_url, site_capability end-to-end
 */
'use strict';

module.exports = async function browserOverhaulProbe({
  context, chrome, vm, tabCreatedEvents, sessionData, mode,
}) {
  if (mode === 'overhaul:zeroDomPollution') {
    const location = new URL('https://example.test/app');
    const setAttrCalls = [];
    let somRootAppended = false;
    let somRootRemoved = false;

    function makeEl(tagName, {id = '', text = '', type = '', top = 20} = {}) {
      const attrs = {};
      if (type) attrs.type = type;
      const el = {
        nodeType: 1,
        tagName,
        id,
        type,
        innerText: text,
        isConnected: true,
        previousElementSibling: null,
        parentElement: null,
        getAttribute: (name) => attrs[name] ?? null,
        setAttribute: (name, value) => {
          setAttrCalls.push({tagName, name, value});
          attrs[name] = value;
        },
        matches: () => false,
        getBoundingClientRect: () => ({
          x: 20, y: top, left: 20, top, right: 140, bottom: top + 24, width: 120, height: 24,
        }),
        scrollIntoView() {},
      };
      return el;
    }

    const submitBtn = makeEl('BUTTON', {id: 'submit-order', text: 'Submit'});
    const plainBtn = makeEl('BUTTON', {text: 'Second'});
    plainBtn.previousElementSibling = submitBtn;
    const bodyEl = {
      nodeType: 1, tagName: 'BODY', id: '', parentElement: null, previousElementSibling: null,
    };
    submitBtn.parentElement = bodyEl;
    plainBtn.parentElement = bodyEl;
    const somRoot = {
      id: 'tofu-som-overlay-root',
      style: {},
      children: [],
      appendChild(c) { this.children.push(c); },
      remove() { somRootRemoved = true; },
    };
    const document = {
      title: 'Zero Pollution Page',
      documentElement: {
        appendChild(node) {
          if (node && node.id === 'tofu-som-overlay-root') somRootAppended = true;
        },
      },
      createElement: () => ({id: '', style: {}, textContent: '', appendChild() {}}),
      getElementById: (id) => (id === 'tofu-som-overlay-root' && somRootAppended && !somRootRemoved ? somRoot : null),
      querySelectorAll: (sel) => {
        if (sel === '#submit-order') return [submitBtn];
        if (sel.includes('button:nth-of-type(2)')) return [plainBtn];
        return [submitBtn, plainBtn];
      },
      querySelector: (sel) => {
        if (sel === '#submit-order') return submitBtn;
        if (sel.includes('button:nth-of-type(2)')) return plainBtn;
        return null;
      },
      elementFromPoint: () => submitBtn,
    };
    const win = {
      addEventListener() {},
      getComputedStyle: () => ({display: 'block', visibility: 'visible', opacity: '1', pointerEvents: 'auto'}),
    };

    chrome.tabs.get = async (id) => ({
      id, url: 'https://example.test/app', title: 'Zero Pollution Page', status: 'complete',
    });
    chrome.webNavigation.getFrame = async () => ({
      frameId: 0, url: 'https://example.test/app', documentId: 'doc-z1', documentLifecycle: 'active',
    });
    chrome.debugger.sendCommand = async (_target, method) => {
      if (method === 'Page.captureScreenshot') return {data: 'iVBORw0KGgo='};
      return {};
    };
    chrome.scripting.executeScript = async ({func, args}) => {
      const realm = vm.createContext({
        location, document, window: win, args: args || [],
        crypto: context.crypto, innerWidth: 1200, innerHeight: 800,
        getComputedStyle: win.getComputedStyle,
        CSS: {escape: (s) => s},
      });
      const result = await vm.runInContext('(' + func.toString() + ')(...args)', realm);
      return [{frameId: 0, documentId: 'doc-z1', result}];
    };

    context._p1 = {tabId: 7, format: 'detailed'};
    const snap = await vm.runInContext("executeCommand('page_snapshot', _p1)", context);
    const submitRef = snap.value.elements.find(e => e.text === 'Submit').ref;
    const plainRef = snap.value.elements.find(e => e.text === 'Second').ref;

    // Resolve both refs without DOM mutation!
    context._r1 = {tabId: 7, ref: submitRef};
    const resolvedById = await vm.runInContext('_resolvePageSelector(_r1)', context);
    context._r2 = {tabId: 7, ref: plainRef};
    const resolvedByPath = await vm.runInContext('_resolvePageSelector(_r2)', context);

    // Render SoM overlay (still zero data-tofu-ref writes) then screenshot (auto-cleans overlay!)
    context._som = {tabId: 7, show: true};
    const som = await vm.runInContext("executeCommand('page_som_overlay', _som)", context);
    context._shot = {tabId: 7, fullPage: false};
    await vm.runInContext("executeCommand('screenshot_tab', _shot)", context);

    return {
      setAttrCalls,
      submitRef,
      plainRef,
      resolvedById,
      resolvedByPath,
      somCount: som.value.count,
      somRootAppended,
      somRootRemoved,
    };
  }

  if (mode === 'overhaul:pageExecute') {
    chrome.tabs.get = async (id) => ({
      id, url: 'https://strict-csp.test/dashboard', title: 'CSP Dashboard', status: 'complete',
    });
    chrome.webNavigation.getFrame = async () => ({
      frameId: 0, url: 'https://strict-csp.test/dashboard', documentId: 'doc-exec-1', documentLifecycle: 'active',
    });

    let simulateCsp = false;
    const cdpCalls = [];
    chrome.debugger.sendCommand = async (_target, method, params) => {
      cdpCalls.push({method, expression: params && params.expression});
      if (method === 'Runtime.evaluate') {
        try {
          const result = await vm.runInNewContext(params.expression);
          return {result: {value: result}};
        } catch (err) {
          return {
            result: {type: 'object', subtype: 'error'},
            exceptionDetails: {
              text: 'Uncaught',
              exception: {
                className: (err && err.name) || 'Error',
                description: String((err && (err.stack || err.message)) || err),
              },
            },
          };
        }
      }
      return {};
    };
    chrome.scripting.executeScript = async ({func, args}) => {
      if (simulateCsp && func.name === '_executePageScript') {
        return [{frameId: 0, documentId: 'doc-exec-1', result: {
          __cspBlocked: true,
          message: "Refused to evaluate a string as JavaScript because 'unsafe-eval' is not an allowed source of script in the following Content Security Policy directive",
        }}];
      }
      const realm = vm.createContext({args: args || []});
      const result = await vm.runInContext('(' + func.toString() + ')(...args)', realm);
      return [{frameId: 0, documentId: 'doc-exec-1', result}];
    };

    // 1. Expression via `code`
    context._e1 = {tabId: 7, code: 'args.a + args.b', args: {a: 20, b: 22}};
    const exprRes = await vm.runInContext("executeCommand('page_execute', _e1)", context);

    // 2. Multi-statement async body via `expression`
    context._e2 = {tabId: 7, expression: 'const x = await Promise.resolve(args.n * 3); return { doubled: x * 2 };', args: {n: 7}};
    const bodyRes = await vm.runInContext("executeCommand('page_execute', _e2)", context);

    // 3. Syntax error classified as `compile` phase
    context._e3 = {tabId: 7, code: 'const broken = ;;;'};
    let compileErr = null;
    try {
      await vm.runInContext("executeCommand('page_execute', _e3)", context);
    } catch (e) {
      compileErr = {message: e.message, phase: e.tofuPhase, code: e.tofuCode, page: e.tofuPage};
    }

    // 4. Runtime error classified as `runtime` phase
    context._e4 = {tabId: 7, code: '(() => { throw new TypeError("boom-runtime"); })()'};
    let runtimeErr = null;
    try {
      await vm.runInContext("executeCommand('page_execute', _e4)", context);
    } catch (e) {
      runtimeErr = {message: e.message, phase: e.tofuPhase, code: e.tofuCode, page: e.tofuPage};
    }

    // 5. Strict CSP triggers automatic CDP Runtime.evaluate fallback!
    simulateCsp = true;
    context._e5 = {tabId: 7, code: 'const v = args.k + 1; return v * 10;', args: {k: 4}};
    const cspRes = await vm.runInContext("executeCommand('page_execute', _e5)", context);

    return {exprRes, bodyRes, compileErr, runtimeErr, cspRes, cdpCallCount: cdpCalls.length};
  }

  if (mode === 'overhaul:automationInheritance') {
    sessionData.automationTabIds = [101];
    // Reset restore memo so we test fresh MV3 wake restoring [101] without clobbering
    vm.runInContext('_automationTabIds.clear(); _forgottenAutomationTabIds.clear(); _automationTabRestore = null;', context);

    // Trigger onCreated from automation opener tab 101 AND from user opener tab 200
    tabCreatedEvents.emit({id: 102, openerTabId: 101, url: 'https://docs.example/child'});
    tabCreatedEvents.emit({id: 201, openerTabId: 200, url: 'https://user.example/child'});
    // Wait for async restore + persist chain
    await vm.runInContext('_automationTabLedgerTail', context);
    await new Promise(r => setTimeout(r, 20));
    await vm.runInContext('_automationTabLedgerTail', context);

    chrome.tabs.query = async () => [
      {id: 101, title: 'Parent Auto', url: 'https://docs.example/', active: false, windowId: 1, index: 0, status: 'complete', pinned: false},
      {id: 102, title: 'Child Auto', url: 'https://docs.example/child', active: true, windowId: 1, index: 1, status: 'complete', pinned: false},
      {id: 200, title: 'User Tab', url: 'https://user.example/', active: false, windowId: 1, index: 2, status: 'complete', pinned: false},
      {id: 201, title: 'User Child', url: 'https://user.example/child', active: false, windowId: 1, index: 3, status: 'complete', pinned: false},
    ];
    const listed = await vm.runInContext("executeCommand('list_tabs', {})", context);
    return {
      listed: listed.map(t => ({id: t.id, automation: t.automation})),
      persisted: sessionData.automationTabIds,
    };
  }

  if (mode === 'overhaul:missingCommands') {
    const location = new URL('https://example.test/downloads');
    const checkbox = {
      nodeType: 1,
      tagName: 'INPUT',
      id: 'agree-box',
      type: 'checkbox',
      checked: false,
      disabled: false,
      isConnected: true,
      labels: [{innerText: 'Accept terms'}],
      getAttribute: () => null,
      closest: () => null,
      click() { this.checked = !this.checked; },
      dispatchEvent() {},
      getBoundingClientRect: () => ({width: 16, height: 16, left: 10, top: 10, right: 26, bottom: 26}),
      scrollIntoView() {},
    };
    const dlLink = {
      tagName: 'A',
      innerText: 'Download Report PDF',
      href: 'https://example.test/files/report.pdf',
      getAttribute: (name) => name === 'href' ? '/files/report.pdf' : (name === 'download' ? 'report.pdf' : null),
      closest: () => null,
      querySelector: () => null,
    };
    const hiddenEl = {
      tagName: 'DIV',
      isConnected: true,
      getBoundingClientRect: () => ({width: 0, height: 0}),
    };
    const document = {
      title: 'Downloads Page',
      getElementById: () => null,
      querySelector: (sel) => {
        if (sel === '#agree-box') return checkbox;
        if (sel === '#spinner') return hiddenEl;
        if (sel === '#gone') return null;
        return null;
      },
      querySelectorAll: (sel) => {
        if (sel === '#agree-box') return [checkbox];
        if (sel.includes('checkbox')) return [checkbox];
        if (sel.includes('a[href]')) return [dlLink];
        return [];
      },
    };
    const win = {
      getComputedStyle: (el) => el === hiddenEl
        ? {display: 'none', visibility: 'hidden', opacity: '0', pointerEvents: 'none'}
        : {display: 'block', visibility: 'visible', opacity: '1', pointerEvents: 'auto'},
    };

    chrome.tabs.get = async (id) => ({
      id, url: 'https://example.test/downloads', title: 'Downloads Page', status: 'complete',
    });
    chrome.webNavigation.getFrame = async () => ({
      frameId: 0, url: 'https://example.test/downloads', documentId: 'doc-dl-1', documentLifecycle: 'active',
    });
    chrome.scripting.executeScript = async ({func, args}) => {
      const realm = vm.createContext({
        location, document, window: win, args: args || [], URL,
        Event: class Event { constructor(t) { this.type = t; } },
        CSS: {escape: (s) => s},
      });
      const result = await vm.runInContext('(' + func.toString() + ')(...args)', realm);
      return [{frameId: 0, documentId: 'doc-dl-1', result}];
    };

    context.btoa = (bin) => Buffer.from(bin, 'binary').toString('base64');
    context.fetch = async (url) => {
      if (String(url).includes('api.github.com')) {
        return {
          ok: true,
          status: 200,
          url,
          headers: {get: (h) => h.toLowerCase() === 'content-type' ? 'application/json' : null},
          json: async () => ({number: 42, title: 'Fix browser tools'}),
        };
      }
      const bytes = Buffer.from('hello-pdf-bytes');
      return {
        ok: true,
        status: 200,
        url,
        headers: {get: (h) => h.toLowerCase() === 'content-type' ? 'application/pdf' : null},
        arrayBuffer: async () => bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength),
      };
    };

    // 1. page_check by text
    context._c1 = {tabId: 7, frameId: 0, expectedDocumentId: 'doc-dl-1', text: 'Accept terms', checked: true};
    const checkRes = await vm.runInContext("executeCommand('page_check', _c1)", context);

    // 2. resolve_download_url by text
    context._c2 = {tabId: 7, text: 'Download Report PDF'};
    const resolvedUrl = await vm.runInContext("executeCommand('resolve_download_url', _c2)", context);

    // 3. download_url
    context._c3 = {url: resolvedUrl.url};
    const downloaded = await vm.runInContext("executeCommand('download_url', _c3)", context);

    // 4. site_capability (github.read_issue)
    context._c4 = {site: 'github', operation: 'read_issue', params: {owner: 'acme', repo: 'tofu', number: 42}};
    const siteRes = await vm.runInContext("executeCommand('site_capability', _c4)", context);

    // 5. wait_for_element: hidden + detached
    context._c5 = {tabId: 7, selector: '#spinner', condition: 'hidden', timeout: 500};
    const waitHidden = await vm.runInContext("executeCommand('wait_for_element', _c5)", context);
    context._c6 = {tabId: 7, selector: '#gone', condition: 'detached', timeout: 500};
    const waitDetached = await vm.runInContext("executeCommand('wait_for_element', _c6)", context);

    return {
      checkRes: checkRes.value,
      resolvedUrl,
      downloaded: {
        bytes: downloaded.bytes,
        decoded: Buffer.from(downloaded.dataBase64, 'base64').toString('utf8'),
        contentType: downloaded.contentType,
      },
      siteRes: {ok: siteRes.ok, transport: siteRes.transport, title: siteRes.data && siteRes.data.title},
      waitHidden: waitHidden.found,
      waitDetached: waitDetached.found,
    };
  }

  throw new Error(`Unknown overhaul probe mode: ${mode}`);
};
