// Isolated runner: the repository Vitest config intentionally includes only
// frontend/src. No project configuration or generated frontend is changed.
import { defineConfig } from 'vitest/config';

export default defineConfig({
  test: {
    include: ['tests/perf_project_owner/frontend.owner.test.ts'],
    environment: 'jsdom',
    watch: false,
    testTimeout: 300_000,
    hookTimeout: 300_000,
  },
});
