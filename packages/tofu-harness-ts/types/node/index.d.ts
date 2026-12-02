/**
 * Minimal build-only Node.js ambient declarations used as a fallback when
 * `@types/node` is not installed in `node_modules/@types`.
 *
 * This file is NEVER emitted to `dist/` and NEVER shipped in the published npm
 * package. Public SDK APIs deliberately avoid exposing Node-only types so
 * downstream consumers with or without `@types/node` experience zero conflicts.
 */

declare module "node:child_process" {
  export interface SpawnOptions {
    cwd?: string;
    env?: Record<string, string | undefined>;
    stdio?: Array<"pipe" | "ignore" | "inherit"> | "pipe" | "ignore" | "inherit";
    windowsHide?: boolean;
  }

  export interface ReadableChunkStream {
    setEncoding?(encoding: string): void;
    on(event: "data", listener: (chunk: string | Uint8Array) => void): this;
    on(event: string, listener: (...args: unknown[]) => void): this;
  }

  export interface ChildProcess {
    readonly pid?: number;
    readonly exitCode: number | null;
    readonly signalCode: string | null;
    readonly killed: boolean;
    readonly stdout: ReadableChunkStream | null;
    readonly stderr: ReadableChunkStream | null;
    kill(signal?: string | number): boolean;
    on(event: "exit", listener: (code: number | null, signal: string | null) => void): this;
    on(event: "error", listener: (err: Error) => void): this;
    once(event: "exit", listener: (code: number | null, signal: string | null) => void): this;
    once(event: "error", listener: (err: Error) => void): this;
    off(event: "exit", listener: (code: number | null, signal: string | null) => void): this;
    off(event: "error", listener: (err: Error) => void): this;
  }

  export function spawn(
    command: string,
    args?: readonly string[],
    options?: SpawnOptions,
  ): ChildProcess;
}

declare module "node:fs/promises" {
  export function mkdir(
    path: string,
    options?: { recursive?: boolean },
  ): Promise<string | undefined>;
}

declare module "node:fs" {
  export function mkdtempSync(prefix: string): string;
  export function rmSync(
    path: string,
    options?: { recursive?: boolean; force?: boolean },
  ): void;
}

declare module "node:os" {
  export function tmpdir(): string;
}

declare module "node:path" {
  export function join(...paths: string[]): string;
  export function resolve(...paths: string[]): string;
}
