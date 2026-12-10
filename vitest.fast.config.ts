import { defineConfig, mergeConfig } from 'vitest/config';
import baseConfig from './vitest.config';

/**
 * Fast test config: excludes slow binary-execution and integration tests.
 * Use `npm test -- --run` for fast feedback during development.
 * Use `npm run test:full` to run ALL tests including binary, integration, and Python.
 */
export default mergeConfig(baseConfig, defineConfig({
  test: {
    exclude: [
      'node_modules',
      'dist',
      'coverage',
      'src/test-utils/**',
      '**/*.d.ts',
      // Slow tests excluded from fast runs (require built binary or TUI)
      'src/cli/__tests__/binary-execution*.test.ts',
      'src/cli/__tests__/*-binary-execution*.test.ts',
      'src/cli/__tests__/*tui*.test.ts',
      'src/cli/__tests__/init-command-execution.test.ts',
      'src/cli/__tests__/feedback-command-execution.test.ts',
      'src/cli/__tests__/view-log-command.test.ts',
      // MCP integration tests (require real server connection, slow/flaky)
      '**/mcp-timeout-validation.test.ts',
      'src/mcp/__tests__/mcp-integration.test.ts',
      // Real-daemon integration tests spawn a warm daemon child plus a cold
      // Vitest child; they run in the full suite only to keep the fast
      // loop inside the Wave 1 performance envelope.
      'src/test-daemon/__tests__/daemon-real.integration.test.ts',
      'src/__tests__/integration/**',
      'src/__tests__/e2e/**',
      // Heavy historical controller-generation and retired legacy migration suites.
      // These test older controller generations / retired pre-2.0 cutovers or
      // invoke `npm run build` mid-test; keep them in `npm run test:full` while
      // release verification runs the packed-artifact `verify-controller-upgrade.mjs` gate.
      'src/utils/__tests__/controller-generation-migration.test.ts',
      'src/utils/__tests__/controller-generation-public.test.ts',
      'src/utils/__tests__/merge-queue.test.ts',
      'src/utils/__tests__/managed-controller-recovery.test.ts',
      'src/utils/__tests__/migration-inventory.test.ts',
      'src/utils/__tests__/native-git-merge-characterization.test.ts',
      'src/utils/__tests__/juno-002-source-toolchain.test.ts',
      'src/utils/__tests__/juno-002-controller-init.integration.test.ts',
      'src/utils/__tests__/bolt-hard-cut-assets.test.ts',
      'src/utils/__tests__/metadata-evacuation.test.ts',
      'src/utils/__tests__/workspace-relocation.test.ts',
      'src/utils/__tests__/lifecycle-simplification-baseline.test.ts',
    ],
    // No coverage in fast mode for speed
    coverage: {
      enabled: false,
    },
  },
}));
