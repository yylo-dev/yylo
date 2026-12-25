#!/usr/bin/env node
// Compare built public launchers. Keep the Ledger installation, Node, cwd and
// session scope constant. No controller, provider or live session is required.
import { spawnSync } from 'node:child_process';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { strict as assert } from 'node:assert';

const [baseline, candidate = fileURLToPath(new URL('../dist/bin/yylo.sh', import.meta.url))] = process.argv.slice(2);
if (!baseline) throw new Error('Usage: node scripts/benchmark-cli-startup.mjs BASELINE_WRAPPER [CANDIDATE_WRAPPER]');
const launches = [resolve(baseline), resolve(candidate)];
const cwd = mkdtempSync(join(tmpdir(), 'yylo-startup-'));
const env = {
  PATH: process.env.PATH, HOME: cwd, XDG_STATE_HOME: join(cwd, 'state'),
  NO_COLOR: '1', YYLO_CONTINUE_SCOPE: 'benchmark', YYLO_SESSION_METADATA_DIRECTORY: join(cwd, 'sessions'),
};
const median = values => values.sort((a, b) => a - b)[Math.floor(values.length / 2)];
try {
  for (const args of [['--version'], ['--help'], ['cc', '--help'], ['continue-scope', '--json'], ['ledger', '--help']]) {
    const times = [[], []];
    let expected;
    for (let i = 0; i <= 7; i++) {
      for (const index of i % 2 ? [1, 0] : [0, 1]) {
        const start = performance.now();
        const result = spawnSync(launches[index], args, { cwd, env, encoding: 'utf8', timeout: 30000 });
        const elapsed = performance.now() - start;
        if (result.error) throw result.error;
        assert.equal(result.status, 0, result.stderr);
        assert.ok(result.stdout.length > 0);
        expected ??= result.stdout;
        assert.equal(result.stdout, expected);
        if (i) times[index].push(elapsed);
      }
    }
    const [before, after] = times.map(median);
    console.log(JSON.stringify({ args, samples: 7, baselineMedianMs: before, candidateMedianMs: after, speedup: before / after }));
  }
} finally {
  rmSync(cwd, { recursive: true, force: true });
}
