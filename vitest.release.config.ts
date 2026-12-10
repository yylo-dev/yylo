import { defineConfig, mergeConfig } from 'vitest/config';
import fastConfig from './vitest.fast.config';

/**
 * Release test config: extends the fast suite while skipping the three slow
 * multi-minute real-Git installer/workspace suites that are already covered by
 * `npm run test:managed-assets`, `yy task finish` focused validation, and the
 * packed-artifact `verify-controller-upgrade.mjs` release acceptance gate.
 */
export default mergeConfig(fastConfig, defineConfig({
  test: {
    exclude: [
      'src/utils/__tests__/integration-workspace.test.ts',
      'src/utils/__tests__/managed-project-assets.test.ts',
      'src/utils/__tests__/script-installer.test.ts',
    ],
  },
}));
