/* Navigation response identity for one captured fetch tab. No network requests. */
'use strict';

function _documentUrlKey(value) {
  try {
    const url = new URL(String(value || ''));
    if (url.protocol !== 'http:' && url.protocol !== 'https:') return '';
    url.hash = '';
    return url.href;
  } catch (_) { return ''; }
}

function _documentRetryAfter(headers) {
  if (!headers || typeof headers !== 'object') return null;
  const key = Object.keys(headers).find(name => name.toLowerCase() === 'retry-after');
  if (!key || typeof headers[key] !== 'string') return null;
  const value = headers[key].trim();
  // Only the protocol's delta-seconds or IMF-fixdate forms can cross the bridge.
  if (/^\d+$/.test(value) && Number.isSafeInteger(Number(value))) return String(Number(value));
  if (/^(?:Mon|Tue|Wed|Thu|Fri|Sat|Sun), \d{2} (?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) \d{4} \d{2}:\d{2}:\d{2} GMT$/.test(value)
      && Number.isFinite(Date.parse(value))) return value;
  return null;
}

function _observeDocumentNetworkEvent(capture, method, params) {
  const id = String(params.requestId || '');
  if (!id) return;
  if (method === 'Network.requestWillBeSent' && params.type === 'Document') {
    const frameId = String(params.frameId || ''), loaderId = String(params.loaderId || '');
    const url = _documentUrlKey(params.request && params.request.url);
    if (!frameId || !loaderId || !url) { capture.documentRequests.delete(id); return; }
    // Redirects reuse requestId: invalidate the old response before its next hop.
    capture.documentRequests.delete(id);
    if (capture.documentRequests.size >= NETWORK_CAPTURE_MAX_TRACKED_REQUESTS) {
      capture.documentRequests.delete(capture.documentRequests.keys().next().value);
    }
    capture.documentRequests.set(id, {frameId, loaderId, url, response: null});
  } else if (method === 'Network.responseReceived' && params.type === 'Document') {
    const request = capture.documentRequests.get(id), response = params.response || {};
    if (!request || request.frameId !== String(params.frameId || '') ||
        request.loaderId !== String(params.loaderId || '') ||
        request.url !== _documentUrlKey(response.url)) return;
    const status = response.status;
    if (!Number.isInteger(status) || status < 100 || status > 599) return;
    request.response = {status, retryAfter: _documentRetryAfter(response.headers)};
  } else if (method === 'Network.loadingFailed') {
    capture.documentRequests.delete(id);
  }
}

async function _fetchDocumentIdentity(captureId, tabId) {
  const capture = _networkCaptures.get(String(captureId || ''));
  if (!capture || !capture.cdpAttached || !capture.cdpLease) return null;
  try {
    const tree = await _runWithCdpLease(capture.cdpLease, target =>
      chrome.debugger.sendCommand(target, 'Page.getFrameTree'));
    const page = tree && tree.frameTree && tree.frameTree.frame;
    const document = await chrome.webNavigation.getFrame({tabId, frameId: 0});
    if (!capture.cdpAttached || !page || !page.id || !page.loaderId ||
        !document || !document.documentId || !_documentUrlKey(page.url) ||
        _documentUrlKey(page.url) !== _documentUrlKey(document.url)) return null;
    return {frameId: String(page.id), loaderId: String(page.loaderId),
      url: _documentUrlKey(page.url), documentId: String(document.documentId)};
  } catch (_) { return null; }
}

function _fetchMainDocumentReceipt(captureId, before, after, extraction, tab) {
  const unknown = {status: null, retryAfter: null};
  const capture = _networkCaptures.get(String(captureId || ''));
  if (!capture || !capture.cdpAttached || !before || !after || !extraction ||
      before.frameId !== after.frameId || before.loaderId !== after.loaderId ||
      before.url !== after.url || before.documentId !== after.documentId ||
      extraction.documentId !== after.documentId ||
      _documentUrlKey(tab && tab.url) !== after.url) return unknown;
  const matching = Array.from(capture.documentRequests.values()).filter(request =>
    request.frameId === after.frameId && request.loaderId === after.loaderId &&
    request.url === after.url);
  return matching.length === 1 && matching[0].response ? matching[0].response : unknown;
}
