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
        args: process.argv.slice(2), model: process.env.YYLO_ANTIGRAVITY_MODEL
      }));
    `, { mode: 0o755 });
    await run('--live', '-m', 'custom', '--continue', '--', '--help');
    const { args, model } = JSON.parse(await readFile(join(root, 'received'), 'utf8'));
    expect(model).toBe('custom');
    expect(args).toContain(join(root, 'extensions/pi/antigravity.js'));
    expect(args).toContain('yylo-antigravity');
    expect(args.slice(-3)).toEqual(['--continue', '--', '--help']);
  });
  it('rejects ambiguous prompts and unsupported continuation before spawning', async () => {
    await expect(run('-f', 'absent', 'second')).rejects.toThrow('one prompt source');
    await expect(run('--continue', 'next')).rejects.toThrow('requires Pi UI');
  });
});
