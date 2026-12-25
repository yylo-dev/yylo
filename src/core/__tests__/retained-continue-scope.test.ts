import { execFileSync } from 'node:child_process';
import { mkdtempSync, rmSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { expect, it } from 'vitest';

it('continues the same session through separate retained launchers, not a sibling shell', () => {
  const workingDirectory = mkdtempSync(path.join(os.tmpdir(), 'yylo-retained-cc-'));
  const script = `
    const { noteRetainedContinueLauncher, resolveContinueScopeContext } = require('./src/core/continue-scope.ts');
    const { persistContinueScopeSnapshot } = require('./src/core/session-continuity-state.ts');
    const { prepareSessionBranchExecution } = require('./src/cli/session-branch-workflow.ts');
    const [mode, workingDirectory] = process.argv.slice(1);
    if (mode !== 'direct') noteRetainedContinueLauncher();
    (async () => {
      if (mode === 'save') {
        await persistContinueScopeSnapshot({ workingDirectory, context: resolveContinueScopeContext({}, process.ppid, workingDirectory),
          sessionId: 'session-from-same-shell', serializedSettings: JSON.stringify({ version: 1, subagent: 'pi' }) });
      } else {
        const options = { continueFromLatest: true };
        await prepareSessionBranchExecution(options, { workingDirectory });
        process.stdout.write(options.resume);
      }
    })().catch(e => { console.error(e.message); process.exitCode = 1; });`;
  const run = (mode: string, otherShell = false) => {
    // Each sh stays resident until the child exits. An extra sh models a
    // different calling shell without needing a real provider or terminal.
    const launcher = ['sh', '-c', '"$@"; exit $?', 'launcher', process.execPath,
      '--require', 'tsx/cjs', '-e', script, mode, workingDirectory];
    if (mode === 'direct') launcher.splice(0, 4);
    const [executable, ...args] = otherShell ? ['sh', '-c', '"$@"; exit $?', 'sibling', ...launcher] : launcher;
    return execFileSync(executable!, args, { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'],
      env: { PATH: process.env.PATH, HOME: workingDirectory, YYLO_SESSION_METADATA_DIRECTORY: workingDirectory } });
  };
  try {
    run('save');
    expect(run('continue')).toBe('session-from-same-shell');
    expect(run('direct')).toBe('session-from-same-shell');
    expect(() => run('continue', true)).toThrow(/No previous session found/);
  } finally {
    rmSync(workingDirectory, { recursive: true, force: true });
  }
}, 15000);
