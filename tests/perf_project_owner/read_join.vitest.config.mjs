// Independent diagnostic specification; the pre-aborted case fails on the
// measured source. Run separately so its failure is explicit, not hidden.
import { defineConfig } from 'vitest/config';
export default defineConfig({ test: {
  include: ['tests/perf_project_owner/read_join.test.ts'], environment: 'node', watch: false,
  testTimeout: 300_000, hookTimeout: 300_000,
} });
