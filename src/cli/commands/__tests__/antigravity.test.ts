import { Command } from 'commander';
import { mkdtemp, mkdir, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { configureAntigravityCommand } from '../antigravity.js';

describe('Antigravity command', () => {
  let root: string;
  const originalExit = process.exitCode;
  beforeEach(async () => {
    root = await mkdtemp(join(tmpdir(), 'yy-antigravity-'));
    await mkdir(join(root, 'services'));
  });
  afterEach(async () => {
    vi.unstubAllEnvs();
    process.exitCode = originalExit;
    await rm(root, { recursive: true, force: true });
  });
  async function run(...args: string[]) {
    const cli = new Command().option('-m, --model <id>');
    configureAntigravityCommand(cli, root);
    await cli.parseAsync(['antigravity', '-w', root, ...args], { from: 'user' });
  }
  it('preserves file bytes, routes global model and resume, and propagates failures', async () => {
    const prompt = '  $HOME\n!echo hello\n';
    await writeFile(join(root, 'prompt'), prompt);
    await writeFile(join(root, 'services/antigravity-acp.mjs'), `
      import { writeFileSync } from 'node:fs';
      import { text } from 'node:stream/consumers';
      writeFileSync('received', JSON.stringify([await text(process.stdin), ...process.argv.slice(2)]));
      process.exitCode = 7;
    `);
    await run('-f', 'prompt', '-m', 'model', '-r', 'old', '--session-file', 'id');
    expect(process.exitCode).toBe(7);
    expect(JSON.parse(await readFile(join(root, 'received'), 'utf8'))).toEqual([
      prompt, '--model', 'model', '--session', 'old', '--session-file', join(root, 'id'),
    ]);
  });
  it('launches Pi with the packaged extension and keeps prompt data separate from options', async () => {
    vi.stubEnv('PATH', root + ':' + process.env.PATH);
    await writeFile(join(root, 'pi'), `#!/usr/bin/env node
      require('node:fs').writeFileSync('received', JSON.stringify({
        args: process.argv.slice(2),
        model: process.env.YYLO_ANTIGRAVITY_MODEL,
        autoExit: process.env.YYLO_ANTIGRAVITY_AUTO_EXIT ?? null,
        captureFile: Boolean(process.env.YYLO_ANTIGRAVITY_CAPTURE_FILE),
      }));
    `, { mode: 0o755 });
    await run('--live', '-m', 'custom', '--continue', '--', '--help');
    const { args, model, autoExit, captureFile } = JSON.parse(await readFile(join(root, 'received'), 'utf8'));
    expect(model).toBe('custom');
    expect(autoExit).toBe('1');
    expect(captureFile).toBe(true);
    expect(args).toContain(join(root, 'extensions/pi/antigravity.js'));
    expect(args).toContain('yylo-antigravity');
    expect(args.slice(-3)).toEqual(['--continue', '--', '--help']);
  });

  it('keeps bare Pi UI interactive and supports --no-auto-exit override', async () => {
    vi.stubEnv('PATH', root + ':' + process.env.PATH);
    vi.stubEnv('YYLO_ANTIGRAVITY_AUTO_EXIT', '1');
    await writeFile(join(root, 'pi'), `#!/usr/bin/env node
      require('node:fs').writeFileSync('received', JSON.stringify({
        args: process.argv.slice(2),
        autoExit: process.env.YYLO_ANTIGRAVITY_AUTO_EXIT ?? null,
      }));
    `, { mode: 0o755 });

    await run('--pi-ui');
    expect(JSON.parse(await readFile(join(root, 'received'), 'utf8')).autoExit).toBeNull();

    await run('--live', '--no-auto-exit', 'stay open');
    const override = JSON.parse(await readFile(join(root, 'received'), 'utf8'));
    expect(override.autoExit).toBeNull();
    expect(override.args.slice(-2)).toEqual(['--', 'stay open']);
  });

  it('supports -i, --session-dir, --session-file, and propagates error capture as exit code 1', async () => {
    vi.stubEnv('PATH', root + ':' + process.env.PATH);
    await writeFile(join(root, 'prompt.md'), 'Run check\n');
    await writeFile(join(root, 'pi'), `#!/usr/bin/env node
      const fs = require('node:fs');
      const countFile = 'calls.json';
      const calls = fs.existsSync(countFile) ? JSON.parse(fs.readFileSync(countFile, 'utf8')) : [];
      calls.push({
        args: process.argv.slice(2),
        autoExit: process.env.YYLO_ANTIGRAVITY_AUTO_EXIT,
        sessionFile: process.env.YYLO_ANTIGRAVITY_SESSION_FILE,
      });
      fs.writeFileSync(countFile, JSON.stringify(calls));
      if (process.env.SIMULATE_CAPTURE_ERROR === '1' && process.env.YYLO_ANTIGRAVITY_CAPTURE_FILE) {
        fs.writeFileSync(process.env.YYLO_ANTIGRAVITY_CAPTURE_FILE, JSON.stringify({
          type: 'result', subtype: 'error', is_error: true, error: 'ACP failed',
        }));
      }
    `, { mode: 0o755 });

    await run('--live', '-i', '2', '-f', 'prompt.md', '--session-dir', 'pi-sessions', '--session-file', 'acp.txt');
    expect(process.exitCode).toBe(0);
    const calls = JSON.parse(await readFile(join(root, 'calls.json'), 'utf8'));
    expect(calls).toHaveLength(2);
    expect(calls[0].autoExit).toBe('1');
    expect(calls[0].sessionFile).toBe(join(root, 'acp.txt'));
    expect(calls[0].args).toContain('--session-dir');
    expect(calls[0].args).toContain(join(root, 'pi-sessions'));

    vi.stubEnv('SIMULATE_CAPTURE_ERROR', '1');
    await run('--live', '-i', '2', '-f', 'prompt.md');
    expect(process.exitCode).toBe(1);
    const afterError = JSON.parse(await readFile(join(root, 'calls.json'), 'utf8'));
    // Stopped after the first failing iteration rather than running iteration 2.
    expect(afterError).toHaveLength(3);
  });

  it('rejects ambiguous prompts and unsupported options before spawning', async () => {
    await expect(run('-f', 'absent', 'second')).rejects.toThrow('one prompt source');
    await expect(run('--continue', 'next')).rejects.toThrow('requires Pi UI');
    await expect(run('--session-dir', 'sessions', 'next')).rejects.toThrow('--session-dir requires Pi UI');
    await expect(run('--auto-exit', 'next')).rejects.toThrow('require Pi UI');
    await expect(run('--live', '-i', '0', 'next')).rejects.toThrow('positive integer');
    await expect(run('--live', '-i', '1')).rejects.toThrow('--max-iterations requires a prompt');
    await expect(run('--live', '-i', '2', '--no-auto-exit', 'next')).rejects.toThrow('multiple iterations');
  });
});
