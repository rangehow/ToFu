import { configDefaults, defineConfig } from 'vitest/config';

// Vitest owns co-located unit tests for pure TypeScript modules under
// frontend/src (new behavior lands as *.test.ts next to its owner). The
// legacy node --test *.test.cjs harnesses keep their own npm scripts; this
// runner deliberately does not pick them up.

// Vitest's default hang guard also counts imports on a busy host.
const PER_TEST_HANG_GUARD_MS = 300_000;

// Keep latency checks in every full run. Give each its own phase after the
// parallel unit files so worker startup does not dominate the measurement.
const measured = [
  'frontend/src/features/world/layout.test.ts',
  'frontend/src/features/coordinator-task-history.test.ts',
];

export default defineConfig({
  test: {
    projects: [
      {
        extends: true,
        test: {
          name: 'unit',
          include: ['frontend/src/**/*.test.ts'],
          exclude: [...configDefaults.exclude, ...measured],
        },
      },
      ...measured.map((file, index) => ({
        extends: true,
        test: { name: file.split('/').pop(), include: [file], sequence: { groupOrder: index + 1 } },
      })),
    ],
    environment: 'node',
    watch: false,
    testTimeout: PER_TEST_HANG_GUARD_MS,
    hookTimeout: PER_TEST_HANG_GUARD_MS,
  },
});
