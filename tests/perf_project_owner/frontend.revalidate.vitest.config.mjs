// Independent revalidation only: no .env discovery, no project cache writes,
// no browser and no loopback fixture. Run through fault_offline_runner.py.
import { defineConfig } from 'vitest/config';
import { join } from 'node:path';

if (!process.env.SCRATCH || !process.env.TMPDIR || process.env.TOFU_FAULT_SECCOMP !== '1') {
  throw new Error('launch through the seccomp runner in an env -i scratch environment');
}
export default defineConfig({
  envFile: false,
  envDir: process.env.SCRATCH,
  cacheDir: join(process.env.TMPDIR, 'vite-cache'),
  test: {
    include: [
      'tests/perf_project_owner/read_join.test.ts',
      'tests/perf_project_owner/frontend.owner.test.ts',
      'tests/perf_project_owner/fault_surface.test.ts',
      'tests/perf_project_owner/frontend.revalidate.test.ts',
    ],
    environment: 'jsdom',
    environmentOptions: { jsdom: { url: 'http://synthetic.invalid/' } },
    pool: 'threads',
    maxWorkers: 1,
    fileParallelism: false,
    watch: false,
    testTimeout: 300_000,
    hookTimeout: 300_000,
  },
});
