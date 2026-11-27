/* Exercise the shipped fetch command with deterministic CDP navigation events. */
'use strict';
module.exports = async function mainDocumentProbe({context, chrome, vm, scenario}) {
  const status = Number(scenario) || 429;
  const startUrl = 'https://example.test/start';
  const finalUrl = ['redirect', 'redirect-failed'].includes(scenario)
    ? 'https://example.test/final' : startUrl;
  const rootFrame = 'root-frame', loader = 'loader-1', requestId = 'document-1';
  let frame = {id: rootFrame, loaderId: loader, url: finalUrl};
  let docId = 'document-identity';
  let currentUrl = 'about:blank';
  chrome.webNavigation.getFrame = async () => ({frameId: 0, documentId: docId, url: currentUrl});
  chrome.debugger.sendCommand = async (_target, method) => {
    if (method === 'Page.getFrameTree') return {frameTree: {frame: {...frame}}};
    return {};
  };
  chrome.tabs.get = async id => ({id, url: currentUrl, title: 'Probe', status: 'complete'});
  const emit = (tabId, method, params) => chrome.debugger.onEvent.emit({tabId}, method, params);
  chrome.tabs.update = async (tabId) => {
    currentUrl = finalUrl;
    const request = (id, frameId, loaderId, url) => emit(tabId, 'Network.requestWillBeSent', {
      requestId: id, frameId, loaderId, type: 'Document', request: {url, method: 'GET'},
    });
    const response = (id, frameId, loaderId, url, code, type = 'Document', owner = tabId) =>
      emit(owner, 'Network.responseReceived', {requestId: id, frameId, loaderId, type,
        response: {url, status: code, mimeType: 'application/json', headers: {'Retry-After': '60'}}});
    request(requestId, rootFrame, loader, startUrl);
    if (['redirect', 'redirect-failed', 'same-url-redirect'].includes(scenario)) {
      response(requestId, rootFrame, loader, startUrl, 302);
      request(requestId, rootFrame, loader, finalUrl);
    }
    // Noise deliberately uses the same URL, but belongs to different identities.
    response('child', 'child-frame', 'child-loader', finalUrl, 500);
    response('script', rootFrame, loader, finalUrl, 500, 'Script');
    response(requestId, rootFrame, loader, finalUrl, 500, 'Document', tabId + 1);
    if (!['missing', 'redirect-failed', 'same-url-redirect'].includes(scenario)) {
      response(requestId, rootFrame, loader, finalUrl, status);
    }
    if (scenario === 'ambiguous') request('second-document', rootFrame, loader, finalUrl);
    if (scenario === 'failed' || scenario === 'redirect-failed') {
      emit(tabId, 'Network.loadingFailed', {requestId});
    }
    if (scenario === 'detached') chrome.debugger.onDetach.emit({tabId}, 'replaced_with_devtools');
    return {id: tabId, url: currentUrl, title: 'Probe', status: 'complete'};
  };
  const originalExecute = chrome.scripting.executeScript;
  chrome.scripting.executeScript = async details => {
    const result = await originalExecute(details);
    if (details.func && details.func.name === '_extractContent') {
      result[0].documentId = docId;
      if (scenario === 'loader-changed') frame = {...frame, loaderId: 'loader-2'};
      if (scenario === 'document-changed') docId = 'document-identity-2';
    }
    return result;
  };
  vm.runInContext('waitForTabLoad = async () => {}; _waitForCapturedPageSettle = async () => {};', context);
  return vm.runInContext(`cmdFetchUrl({url: '${startUrl}'})`, context);
};
