/**
 * Project served build identities (both push-channel build IDs and the full
 * `/static/vite/manifest.json` chunk graph) into an update notice.
 *
 * Detecting only `main-[hash].js` misses deploys that rotate lazy chunks
 * (e.g. `connectivity-banner-host-*.js`) without changing the entry hash.
 */

export interface BuildManifestSnapshot {
  /** ETag header returned for `/static/vite/manifest.json`, when present. */
  readonly etag?: string | null;
  /** Raw JSON text of `/static/vite/manifest.json`, when present. */
  readonly body?: string | null;
}

export interface BuildWatchControllerPorts {
  subscribeBuildId(listener: (buildId: string) => void): () => void;
  loadedBuildId(): string | null;
  showUpdateNotice(buildId: string | null): void;
  /** Optional lifecycle triggers (push reconnect, visibility wake) that should
   * re-verify the served Vite manifest against the page's loaded baseline. */
  subscribeManifestCheck?(listener: () => void): () => void;
  /** Optional reader for `/static/vite/manifest.json` (`cache: 'no-store'`). */
  fetchManifest?(signal?: AbortSignal): Promise<BuildManifestSnapshot | string | null>;
  onError?(error: unknown): void;
}

export interface BuildWatchController {
  start(): void;
  checkManifest(): Promise<void>;
  destroy(): void;
}

export interface ParsedViteManifestIdentity {
  /** Exact canonical representation of all manifest entries and lazy chunks. */
  readonly canonical: string;
  /** Compact stable build identifier suitable for update notices. */
  readonly fingerprint: string;
  /** Entry bundle basename (e.g. `main-abc123.js`) if present in the manifest. */
  readonly mainFile: string | null;
}

const BUILD_ID_PATTERN = /^(?:main-[A-Za-z0-9_-]+\.js|(?:manifest|sha256|etag):[A-Za-z0-9_.:-]{4,160})$/;

function normalizedBuildId(value: string | null): string | null {
  if (!value || value.length > 180) return null;
  return BUILD_ID_PATTERN.test(value) ? value : null;
}

function basenameOf(filePath: string): string {
  const idx = filePath.lastIndexOf('/');
  return idx >= 0 ? filePath.slice(idx + 1) : filePath;
}

/** Deterministic synchronous 64-bit FNV-1a pair (works in non-HTTPS contexts and jsdom). */
function stableHash64Hex(input: string): string {
  let h1 = 0x811c9dc5;
  let h2 = 0x9e3779b9;
  for (let i = 0; i < input.length; i += 1) {
    const code = input.charCodeAt(i);
    h1 ^= code;
    h1 = Math.imul(h1, 0x01000193);
    h2 ^= code ^ (i & 0xff);
    h2 = Math.imul(h2, 0x85ebca6b);
  }
  return (h1 >>> 0).toString(16).padStart(8, '0')
    + (h2 >>> 0).toString(16).padStart(8, '0');
}

function sortedStringList(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  const items: string[] = [];
  for (const item of value) {
    if (typeof item === 'string' && item) items.push(item);
  }
  return items.sort();
}

/**
 * Compute a deterministic identity over a parsed Vite `manifest.json` object,
 * covering the entry chunk AND every lazy chunk, stylesheet, and asset edge.
 * Returns `null` for malformed, non-object, or asset-less payloads.
 */
export function fingerprintViteManifest(manifest: unknown): ParsedViteManifestIdentity | null {
  if (!manifest || typeof manifest !== 'object' || Array.isArray(manifest)) return null;
  const record = manifest as Record<string, unknown>;
  const keys = Object.keys(record).sort();
  if (keys.length === 0) return null;

  let mainFile: string | null = null;
  const canonicalParts: string[] = [];
  let fileCount = 0;

  for (const key of keys) {
    const rawEntry = record[key];
    if (!rawEntry || typeof rawEntry !== 'object' || Array.isArray(rawEntry)) continue;
    const entry = rawEntry as Record<string, unknown>;
    const file = typeof entry.file === 'string' ? entry.file.trim() : '';
    if (!file) continue;
    fileCount += 1;

    const base = basenameOf(file);
    if (key === 'frontend/src/main.ts') {
      mainFile = base;
    } else if (!mainFile && entry.isEntry === true && /^main-[A-Za-z0-9_-]+\.js$/.test(base)) {
      mainFile = base;
    }

    const css = sortedStringList(entry.css);
    const assets = sortedStringList(entry.assets);
    const imports = sortedStringList(entry.imports);
    const dynamicImports = sortedStringList(entry.dynamicImports);
    canonicalParts.push(JSON.stringify([key, file, css, assets, imports, dynamicImports]));
  }

  if (fileCount === 0) return null;
  const canonical = canonicalParts.join('\n');
  return {
    canonical,
    fingerprint: `manifest:${stableHash64Hex(canonical)}`,
    mainFile,
  };
}

function normalizeEtag(etag: string | null | undefined): string | null {
  if (typeof etag !== 'string') return null;
  const cleaned = etag.trim().replace(/^W\//i, '').replace(/^"+|"+$/g, '');
  if (!cleaned) return null;
  const safeToken = cleaned.replace(/[^A-Za-z0-9_.:-]/g, '_').slice(0, 120);
  return safeToken ? `etag:${safeToken}` : null;
}

export function parseBuildManifestSnapshot(
  snapshot: BuildManifestSnapshot | string | null | undefined,
): ParsedViteManifestIdentity | null {
  if (!snapshot) return null;
  const body = typeof snapshot === 'string' ? snapshot : snapshot.body ?? null;
  const etag = typeof snapshot === 'string' ? null : snapshot.etag ?? null;

  if (typeof body === 'string') {
    const trimmed = body.trim();
    if (!trimmed.startsWith('{')) return null;
    try {
      const parsed: unknown = JSON.parse(trimmed);
      return fingerprintViteManifest(parsed);
    } catch {
      return null;
    }
  }

  const normalizedTag = normalizeEtag(etag);
  if (!normalizedTag) return null;
  return {
    canonical: normalizedTag,
    fingerprint: normalizedTag,
    mainFile: null,
  };
}

export function createBuildWatchController(
  ports: BuildWatchControllerPorts,
): BuildWatchController {
  let unsubscribeBuild: (() => void) | undefined;
  let unsubscribeManifest: (() => void) | undefined;
  let destroyed = false;
  let availableBuildId: string | null = null;
  let pushUpdateId: string | null = null;
  let manifestUpdateId: string | null = null;
  let baselineCanonical: string | null = null;
  let activeController: AbortController | null = null;
  let inFlightCheck: Promise<void> | null = null;
  let recheckQueued = false;

  const publishNotice = (): void => {
    const next = pushUpdateId ?? manifestUpdateId;
    if (next === availableBuildId) return;
    ports.showUpdateNotice(next);
    availableBuildId = next;
  };

  const runManifestCheck = async (): Promise<void> => {
    if (destroyed || !ports.fetchManifest) return;
    const controller = new AbortController();
    activeController = controller;
    try {
      const snapshot = await ports.fetchManifest(controller.signal);
      if (destroyed || controller.signal.aborted) return;
      const parsed = parseBuildManifestSnapshot(snapshot);
      if (!parsed) return;

      const loaded = normalizedBuildId(ports.loadedBuildId());
      if (loaded && parsed.mainFile && parsed.mainFile !== loaded) {
        manifestUpdateId = parsed.fingerprint;
        publishNotice();
        return;
      }

      if (baselineCanonical === null) {
        baselineCanonical = parsed.canonical;
        return;
      }

      manifestUpdateId = parsed.canonical === baselineCanonical ? null : parsed.fingerprint;
      publishNotice();
    } catch (error) {
      if (!destroyed && !controller.signal.aborted) {
        ports.onError?.(error);
      }
    } finally {
      if (activeController === controller) activeController = null;
    }
  };

  const checkManifest = (): Promise<void> => {
    if (destroyed || !ports.fetchManifest) return Promise.resolve();
    if (inFlightCheck) {
      recheckQueued = true;
      return inFlightCheck;
    }
    let run: Promise<void> | null = null;
    run = (async () => {
      try {
        await runManifestCheck();
        while (recheckQueued && !destroyed) {
          recheckQueued = false;
          await runManifestCheck();
        }
      } finally {
        if (inFlightCheck === run) inFlightCheck = null;
      }
    })();
    inFlightCheck = run;
    return run;
  };

  return {
    start() {
      if (destroyed || unsubscribeBuild) return;
      unsubscribeBuild = ports.subscribeBuildId(candidate => {
        if (destroyed) return;
        try {
          const served = normalizedBuildId(candidate);
          const loaded = normalizedBuildId(ports.loadedBuildId());
          if (!served || !loaded) return;
          pushUpdateId = served === loaded ? null : served;
          publishNotice();
        } catch (error) {
          ports.onError?.(error);
        }
      });
      if (ports.fetchManifest) {
        unsubscribeManifest = ports.subscribeManifestCheck?.(() => {
          if (!destroyed) void checkManifest();
        });
        void checkManifest();
      }
    },
    checkManifest,
    destroy() {
      destroyed = true;
      recheckQueued = false;
      activeController?.abort();
      activeController = null;
      unsubscribeBuild?.();
      unsubscribeBuild = undefined;
      unsubscribeManifest?.();
      unsubscribeManifest = undefined;
    },
  };
}
