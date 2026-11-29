// Independent, non-networked component probes; intentionally outside the
// repository's co-located frontend test glob.
import { defineConfig } from 'vitest/config';

export default defineConfig({
  test: {
    include: ['tests/perf_project_owner/fault_*.test.ts'],
    environment: 'jsdom',
    testTimeout: 300_000,
    hookTimeout: 300_000,
    watch: false,
  },
});
