/**
 * Single authority for browser extension security boundaries, URL/secret
 * redaction, domain authorization, batch target isolation, and origin marker
 * match scoping. Loaded synchronously by the service worker; no Chrome or
 * network dependency.
 */

function isProtectedUrl(url) {
  return /^(chrome|edge|chrome-extension|moz-extension|about|file|view-source|chrome-search|devtools|javascript|data):/i
    .test(String(url || '').trim());
}

// Binary assets that Chrome downloads (instead of rendering) when a tab
// navigates to them, and which yield no scrapable text. Mirrors the
// server-side BROWSER_UNRENDERABLE_EXTS list. `.svg` is intentionally excluded.
function isBinaryAssetUrl(url) {
  let path;
  try { path = new URL(String(url || '')).pathname.toLowerCase().replace(/\/+$/, ''); }
  catch (_) { return false; }
  return /\.(pdf|zip|tar|gz|tgz|rar|7z|bz2|xz|jpg|jpeg|png|gif|webp|bmp|ico|mp4|mp3|wav|avi|mov|webm|mkv|flac|ogg|docx?|xlsx?|pptx?|exe|dmg|iso|apk|bin|woff2?|ttf|otf|eot)$/.test(path);
}

function normalizeDomainHost(value) {
  const raw = String(value || '').trim();
  if (!raw) return '';
  let host = raw;
  if (/^[a-z][a-z0-9+.-]*:\/\//i.test(raw)) {
    try { host = new URL(raw).hostname; } catch (_) { return ''; }
  }
  return host.toLowerCase().replace(/^\.+/, '').replace(/^www\./, '').replace(/\.$/, '');
}

function hostnameMatchesExpectedDomain(urlOrHost, expectedDomain) {
  const expected = normalizeDomainHost(expectedDomain);
  if (!expected) return true;
  const actual = normalizeDomainHost(urlOrHost);
  if (!actual) return false;
  return actual === expected || actual.endsWith('.' + expected);
}

function originMarkerMatchPattern(serverUrl) {
  try {
    const parsed = new URL(String(serverUrl || ''));
    if (!['http:', 'https:'].includes(parsed.protocol)) return null;
    const basePath = parsed.pathname.replace(/\/+$/, '');
    return `${parsed.origin}${basePath}/*`;
  } catch (_) {
    return null;
  }
}

/**
 * Enforce outer batch authority fields LAST so individual page_batch steps
 * can never override tabId, frameId, expectedDocumentId, or expectedDomain.
 */
function mergePageBatchStepParams(baseTarget, step) {
  const merged = Object.assign({}, step && typeof step === 'object' ? step : {});
  delete merged.tabId;
  delete merged.frameId;
  delete merged.expectedDocumentId;
  delete merged.expectedDomain;
  return Object.assign(merged, baseTarget || {});
}

const SENSITIVE_QUERY_PARAM_RE = /(?:^|[_-])(token|access[_-]?token|refresh[_-]?token|id[_-]?token|api[_-]?key|apikey|key|secret|auth|authorization|password|passwd|pwd|session|sid|sig|signature|x-amz-signature|x-amz-credential|x-amz-security-token|jwt|bearer|cookie|credential|private[_-]?key|code)$/i;

const SENSITIVE_COOKIE_NAME_RE = /(?:session|sess|sid|token|auth|jwt|secret|csrf|xsrf|key|pass|cred|oauth|sso|refresh|access|bearer|login|ticket)/i;

function redactUrlSecrets(value) {
  const raw = String(value || '');
  if (!raw) return '';
  let parsed;
  try { parsed = new URL(raw); } catch (_) { return raw; }
  if (!['http:', 'https:', 'ws:', 'wss:'].includes(parsed.protocol)) return raw;
  let changed = false;
  if (parsed.username || parsed.password) {
    parsed.username = '';
    parsed.password = '';
    changed = true;
  }
  if (parsed.search) {
    const nextParams = new URLSearchParams();
    for (const [k, v] of parsed.searchParams.entries()) {
      if (SENSITIVE_QUERY_PARAM_RE.test(k) || /^eyJ[A-Za-z0-9_-]{10,}\./.test(v)) {
        nextParams.append(k, '[REDACTED]');
        changed = true;
      } else {
        nextParams.append(k, v);
      }
    }
    if (changed) {
      const qs = nextParams.toString();
      parsed.search = qs ? '?' + qs : '';
    }
  }
  if (parsed.hash && /(?:access_token|id_token|token|code|secret|key)=/i.test(parsed.hash)) {
    parsed.hash = '#[REDACTED]';
    changed = true;
  }
  return changed ? parsed.href : raw;
}

function redactSensitiveText(value) {
  if (typeof value !== 'string' || !value) return value;
  let text = value;
  // Redact embedded URLs carrying credentials or sensitive query params.
  text = text.replace(/\b(?:https?|wss?):\/\/[^\s'"<>\\]+/gi, (match) => redactUrlSecrets(match));
  // Redact Authorization Bearer / Basic credentials.
  text = text.replace(/\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=-]{8,}\b/gi, '$1 [REDACTED]');
  // Redact JWTs (three base64url segments starting with eyJ).
  text = text.replace(/\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b/g, '[REDACTED_JWT]');
  // Redact Tofu API keys and common cloud/provider tokens.
  text = text.replace(/\btofu_(?:live|admin|test)_[A-Za-z0-9_-]{8,}\b/g, '[REDACTED_TOFU_KEY]');
  text = text.replace(/\b(?:sk-[A-Za-z0-9_-]{16,}|gh[pou]_[A-Za-z0-9]{20,}|AKIA[0-9A-Z]{16})\b/g, '[REDACTED_SECRET]');
  // Redact JSON/object secret field string values.
  text = text.replace(
    /("(?:authorization|cookie|set-cookie|x-api-key|x-bridge-secret|api[_-]?key|access[_-]?token|refresh[_-]?token|id[_-]?token|client[_-]?secret|password|passwd|secret|private[_-]?key|session[_-]?token)"\s*:\s*")([^"]*)(")/gi,
    '$1[REDACTED]$3',
  );
  return text;
}

function redactCookieRecord(cookie) {
  const c = cookie || {};
  const isSensitive = !!c.httpOnly || SENSITIVE_COOKIE_NAME_RE.test(String(c.name || ''));
  return {
    name: c.name,
    value: isSensitive ? '[redacted]' : c.value,
    ...(isSensitive ? { redacted: true } : {}),
    domain: c.domain,
    path: c.path,
    secure: !!c.secure,
    httpOnly: !!c.httpOnly,
    expirationDate: c.expirationDate,
  };
}

if (typeof module !== 'undefined' && module.exports) {
  module.exports = {
    isProtectedUrl,
    isBinaryAssetUrl,
    normalizeDomainHost,
    hostnameMatchesExpectedDomain,
    originMarkerMatchPattern,
    mergePageBatchStepParams,
    redactUrlSecrets,
    redactSensitiveText,
    redactCookieRecord,
  };
}
