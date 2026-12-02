/**
 * Managed child-process launcher for the standalone `tofu-harness-db` Rust server.
 *
 * ## Responsibility
 * Spawns `tofu-harness-db serve --data-dir <dir> --bind <host>:<port> [...]`,
 * discovers the actual bound address (supporting race-free ephemeral port `0`),
 * verifies `/health` readiness, returns a ready `HarnessDbClient`, and guarantees
 * clean shutdown on `close()` / `await using` (`Symbol.asyncDispose`).
 *
 * ## Invariants
 * - Zero hidden environment-variable knobs: binary path, durability, bind host/port,
 *   and bearer token are configured explicitly via `ManagedHarnessServerOptions`.
 * - Fail-fast startup: if the spawned binary fails to execute or exits before
 *   `/health` reports `"ok"`, `start()` rejects immediately with exit metadata
 *   and captured stderr instead of hanging until timeout.
 * - Clean graceful teardown: `close()` sends `SIGINT` (matching `tokio::signal::ctrl_c`
 *   in `tofu-harness-db`), waits for process exit, and escalates to `SIGKILL`
 *   only if the shutdown timeout elapses.
 * - `kill(signal)` awaits OS process termination so file locks on `dataDir` are
 *   guaranteed released before reopening the store (e.g. crash-recovery testing).
 */

import { spawn, type ChildProcess } from "node:child_process";
import { mkdir } from "node:fs/promises";

import { HarnessDbClient } from "./client.js";
import type { ClientScope } from "./types.js";

/** Durability level supported by `tofu-harness-db serve --durability`. */
export type DurabilityMode = "strict" | "normal";
/** Vector quantization mode supported by `tofu-harness-db serve --quantization`. */
export type VectorQuantizationMode = "sq8" | "fp32";

/** Configuration options for `ManagedHarnessServer.start`. */
export interface ManagedHarnessServerOptions {
  /** Directory where `tofu-harness-db` persists WAL, CONTROL, blocks, and segments. */
  dataDir: string;
  /** Path to the `tofu-harness-db` executable (defaults to `"tofu-harness-db"` on PATH). */
  binaryPath?: string;
  /** Bind IP address (defaults to `"127.0.0.1"`). */
  host?: string;
  /** TCP port to bind (`0`, the default, asks the OS for an ephemeral free port with zero races). */
  port?: number;
  /** Optional `--durability` flag (`"strict"` or `"normal"`). */
  durability?: DurabilityMode;
  /** Optional `--auto-maintenance` flag enabling background WAL rotation, packing, and GC. */
  autoMaintenance?: boolean;
  /** Optional `--quantization` flag (`"sq8"` or `"fp32"`). */
  quantization?: VectorQuantizationMode;
  /** Optional `--bearer-token` flag enabling constant-time bearer auth & strict explicit scope headers. */
  bearerToken?: string;
  /** Default multi-tenant scope attached to `server.client`. */
  scope?: ClientScope;
  /** Optional custom `fetch` implementation used for `/health` readiness probes and `.client`. */
  fetch?: typeof globalThis.fetch;
  /** Maximum milliseconds to wait for `/health` readiness (default `10_000`). */
  startupTimeoutMs?: number;
  /** Maximum milliseconds to wait for graceful `SIGINT` exit before `SIGKILL` (default `5_000`). */
  shutdownTimeoutMs?: number;
}

const LISTEN_LINE_RE = /listening on (https?:\/\/([^\s:/]+):(\d+))/i;
const MAX_STDERR_CAPTURE_CHARS = 65_536;

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => {
    setTimeout(resolve, ms);
  });
}

async function raceWithTimeout<T>(
  promise: Promise<T>,
  timeoutMs: number,
): Promise<{ timedOut: false; value: T } | { timedOut: true }> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([
      promise.then((value) => ({ timedOut: false as const, value })),
      new Promise<{ timedOut: true }>((resolve) => {
        timer = setTimeout(() => resolve({ timedOut: true }), timeoutMs);
      }),
    ]);
  } finally {
    if (timer !== undefined) {
      clearTimeout(timer);
    }
  }
}

/**
 * Lifecycle handle owning a spawned `tofu-harness-db serve` subprocess.
 *
 * Implements `AsyncDisposable` so Node 20+/22+ callers can use `await using`.
 */
export class ManagedHarnessServer implements AsyncDisposable {
  readonly baseUrl: string;
  readonly host: string;
  readonly port: number;
  readonly dataDir: string;
  readonly client: HarnessDbClient;

  private readonly child: ChildProcess;
  private readonly bearerToken: string | undefined;
  private readonly fetchImpl: typeof globalThis.fetch | undefined;
  private readonly shutdownTimeoutMs: number;
  private readonly exitPromise: Promise<{ code: number | null; signal: string | null }>;
  private hasExited = false;
  private closingPromise: Promise<void> | null = null;
  private stderrTail: string;

  private constructor(params: {
    child: ChildProcess;
    baseUrl: string;
    host: string;
    port: number;
    dataDir: string;
    client: HarnessDbClient;
    bearerToken: string | undefined;
    fetchImpl: typeof globalThis.fetch | undefined;
    shutdownTimeoutMs: number;
    exitPromise: Promise<{ code: number | null; signal: string | null }>;
    getStderrTail: () => string;
  }) {
    this.child = params.child;
    this.baseUrl = params.baseUrl;
    this.host = params.host;
    this.port = params.port;
    this.dataDir = params.dataDir;
    this.client = params.client;
    this.bearerToken = params.bearerToken;
    this.fetchImpl = params.fetchImpl;
    this.shutdownTimeoutMs = params.shutdownTimeoutMs;
    this.exitPromise = params.exitPromise;
    this.stderrTail = params.getStderrTail();

    void this.exitPromise.then(() => {
      this.hasExited = true;
      this.stderrTail = params.getStderrTail();
    });
  }

  /** OS process ID of the running `tofu-harness-db` child process, if available. */
  get pid(): number | undefined {
    return this.child.pid;
  }

  /** Whether the spawned `tofu-harness-db` child process has already terminated. */
  get exited(): boolean {
    return this.hasExited || this.child.exitCode !== null || this.child.signalCode !== null;
  }

  /** Recent captured stderr output from the child process (useful for diagnostics). */
  get stderr(): string {
    return this.stderrTail;
  }

  /**
   * Creates a new `HarnessDbClient` pointed at this managed server with a specific
   * multi-tenant `Scope` (and optional bearer token override).
   */
  clientFor(
    scope?: ClientScope,
    options?: { bearerToken?: string },
  ): HarnessDbClient {
    return new HarnessDbClient({
      baseUrl: this.baseUrl,
      scope,
      bearerToken: options && "bearerToken" in options ? options.bearerToken : this.bearerToken,
      fetch: this.fetchImpl,
    });
  }

  /**
   * Spawns `tofu-harness-db serve`, waits for `/health` readiness, and returns a
   * ready `ManagedHarnessServer` with an initialized `.client`.
   */
  static async start(options: ManagedHarnessServerOptions): Promise<ManagedHarnessServer> {
    if (!options.dataDir || !options.dataDir.trim()) {
      throw new Error("ManagedHarnessServer.start: dataDir must be a non-empty path");
    }
    await mkdir(options.dataDir, { recursive: true });

    const binaryPath = options.binaryPath ?? "tofu-harness-db";
    const host = options.host ?? "127.0.0.1";
    const requestedPort = options.port ?? 0;
    const startupTimeoutMs = options.startupTimeoutMs ?? 10_000;
    const shutdownTimeoutMs = options.shutdownTimeoutMs ?? 5_000;

    const args: string[] = [
      "serve",
      "--data-dir",
      options.dataDir,
      "--bind",
      `${host}:${requestedPort}`,
    ];
    if (options.durability !== undefined) {
      args.push("--durability", options.durability);
    }
    if (options.autoMaintenance === true) {
      args.push("--auto-maintenance");
    }
    if (options.quantization !== undefined) {
      args.push("--quantization", options.quantization);
    }
    if (options.bearerToken !== undefined) {
      args.push("--bearer-token", options.bearerToken);
    }

    const child = spawn(binaryPath, args, {
      stdio: ["ignore", "pipe", "pipe"],
      windowsHide: true,
    });

    let stderrBuf = "";
    let discoveredUrl: string | null =
      requestedPort > 0 ? `http://${host}:${requestedPort}` : null;
    let discoveredHost = host;
    let discoveredPort = requestedPort;
    let spawnErr: Error | null = null;
    let exitedEarly = false;
    let earlyExitInfo: { code: number | null; signal: string | null } | null = null;

    const appendStderr = (chunk: string | Uint8Array): void => {
      const text =
        typeof chunk === "string" ? chunk : new TextDecoder("utf-8").decode(chunk);
      stderrBuf += text;
      if (stderrBuf.length > MAX_STDERR_CAPTURE_CHARS) {
        stderrBuf = stderrBuf.slice(stderrBuf.length - MAX_STDERR_CAPTURE_CHARS);
      }
      const match = LISTEN_LINE_RE.exec(stderrBuf);
      if (match && match[1] && match[2] && match[3]) {
        discoveredUrl = match[1];
        discoveredHost = match[2];
        discoveredPort = Number.parseInt(match[3], 10);
      }
    };

    child.stderr?.setEncoding?.("utf8");
    child.stderr?.on("data", appendStderr);
    child.stdout?.on("data", () => {
      // Drain stdout so the child never blocks on a full OS pipe buffer.
    });

    const exitPromise = new Promise<{ code: number | null; signal: string | null }>(
      (resolve) => {
        child.once("exit", (code, signal) => {
          exitedEarly = true;
          earlyExitInfo = { code, signal };
          resolve({ code, signal });
        });
      },
    );

    child.once("error", (err) => {
      spawnErr = err;
    });

    const deadline = Date.now() + startupTimeoutMs;
    let ready = false;
    let lastProbeErr: unknown = null;

    while (Date.now() < deadline) {
      if (spawnErr !== null) {
        throw new Error(
          `Failed to spawn '${binaryPath}': ${(spawnErr as Error).message}`,
        );
      }
      if (exitedEarly) {
        const info = earlyExitInfo ?? { code: null, signal: null };
        throw new Error(
          `'${binaryPath} serve' exited prematurely (code=${String(info.code)}, signal=${String(info.signal)}). stderr:\n${stderrBuf.trim()}`,
        );
      }

      if (discoveredUrl !== null) {
        try {
          const probeClient = new HarnessDbClient({
            baseUrl: discoveredUrl,
            fetch: options.fetch,
          });
          const health = await probeClient.health();
          if (health.status === "ok") {
            ready = true;
            break;
          }
        } catch (err) {
          lastProbeErr = err;
        }
      }

      await sleep(25);
    }

    if (!ready || discoveredUrl === null) {
      try {
        child.kill("SIGKILL");
      } catch {
        // Ignore if already exited.
      }
      await raceWithTimeout(exitPromise, 1000);
      const reason =
        lastProbeErr instanceof Error ? lastProbeErr.message : String(lastProbeErr ?? "timeout");
      throw new Error(
        `Timed out after ${startupTimeoutMs}ms waiting for '${binaryPath} serve' /health readiness (${reason}). stderr:\n${stderrBuf.trim()}`,
      );
    }

    const client = new HarnessDbClient({
      baseUrl: discoveredUrl,
      scope: options.scope,
      bearerToken: options.bearerToken,
      fetch: options.fetch,
    });

    return new ManagedHarnessServer({
      child,
      baseUrl: discoveredUrl,
      host: discoveredHost,
      port: discoveredPort,
      dataDir: options.dataDir,
      client,
      bearerToken: options.bearerToken,
      fetchImpl: options.fetch,
      shutdownTimeoutMs,
      exitPromise,
      getStderrTail: () => stderrBuf,
    });
  }

  /**
   * Delivers `signal` (default `"SIGKILL"`) directly to the child process and awaits
   * OS process termination so all file locks on `dataDir` are released.
   */
  async kill(signal: string | number = "SIGKILL"): Promise<void> {
    if (this.exited) {
      await this.exitPromise;
      return;
    }
    try {
      this.child.kill(signal);
    } catch {
      // Process may have exited concurrently.
    }
    await this.exitPromise;
  }

  /**
   * Gracefully shuts down `tofu-harness-db serve` via `SIGINT`, escalating to
   * `SIGKILL` if the process does not terminate within `shutdownTimeoutMs`.
   * Safe to call multiple times (idempotent).
   */
  close(): Promise<void> {
    if (this.closingPromise !== null) {
      return this.closingPromise;
    }
    this.closingPromise = (async () => {
      if (this.exited) {
        await this.exitPromise;
        return;
      }
      try {
        // `tofu-harness-db serve` awaits `tokio::signal::ctrl_c()` (SIGINT).
        this.child.kill("SIGINT");
      } catch {
        await this.exitPromise;
        return;
      }

      const race = await raceWithTimeout(this.exitPromise, this.shutdownTimeoutMs);

      if (race.timedOut && !this.exited) {
        try {
          this.child.kill("SIGKILL");
        } catch {
          // Ignore if process exited right before SIGKILL.
        }
        await this.exitPromise;
      }
    })();
    return this.closingPromise;
  }

  /** Implements `AsyncDisposable` for `await using server = await ManagedHarnessServer.start(...)`. */
  async [Symbol.asyncDispose](): Promise<void> {
    await this.close();
  }
}
