import { spawn, type ChildProcess } from 'node:child_process';
import { readFile } from 'node:fs/promises';
import { constants } from 'node:os';
import { join, resolve } from 'node:path';
import { text } from 'node:stream/consumers';
import type { Command } from 'commander';

let active: ChildProcess | undefined;

export function forwardAntigravitySignal(signal: NodeJS.Signals): boolean {
  return active?.kill(signal) ?? false;
}

export function configureAntigravityCommand(program: Command, templates: string): Command {
  return program.command('antigravity')
    .description('Stream an Antigravity ACP answer to stdout (ygg), or open Pi as its UI (ygl)')
    .argument('[prompt...]', 'Literal prompt text')
    .option('-p, --prompt [text]', 'Prompt text, or read stdin when omitted')
    .option('-f, --prompt-file <path>', 'Read the prompt from a UTF-8 file')
    .option('-w, --cwd <path>', 'Agent working directory')
    .option('-m, --model <id>', 'Antigravity model ID (default: agent choice)')
    .option('-r, --resume <id>', 'Load an ACP session by ID')
    .option('--session-file <path>', 'Write the ACP session ID to this file')
    .option('--pi-ui', 'Launch Pi with the bundled Antigravity provider')
    .option('--live', 'Alias for --pi-ui')
    .option('--continue', 'Continue the latest Pi session in this directory (Pi UI only)')
    .addHelpText('after', `
Install the official agent CLI and sign in with agy acp --login.
Set YYLO_ANTIGRAVITY_BIN if agy resolves to the editor. Pi UI also requires pi.
Direct mode declines permission requests. Use Pi for interactive approvals.

  yy antigravity "Explain the failing test"
  ygg -f request.txt --session-file session.txt
  ygl
  yy antigravity --live "Review my changes"

For YYLO orchestration and structured output, use yy -s antigravity -p "..." instead.`)
    .action(async (words: string[], _local, command: Command) => {
      const opts = command.optsWithGlobals();
      const ui = opts.piUi || opts.live;
      if (opts.executionEnvelope) throw new Error('Use -s antigravity for --execution-envelope');
      if (opts.continue && (!ui || opts.resume)) throw new Error('--continue requires Pi UI without --resume');
      if ([words.length > 0, opts.prompt !== undefined, opts.promptFile !== undefined].filter(Boolean).length > 1) {
        throw new Error('Supply one prompt source');
      }
      const cwd = resolve(opts.cwd ?? '.');
      if (!opts.model) {
        const config = await readFile(join(cwd, '.juno_task/config.json'), 'utf8').catch((error: NodeJS.ErrnoException) => {
          if (error.code === 'ENOENT') return '{}';
          throw error;
        });
        opts.model = JSON.parse(config).defaultModels?.antigravity;
      }
      let prompt = words.length ? words.join(' ') : opts.prompt;
      if (opts.promptFile !== undefined) prompt = await readFile(resolve(cwd, opts.promptFile), 'utf8');
      if (prompt === true || (!ui && prompt === undefined && !process.stdin.isTTY)) {
        prompt = await text(process.stdin);
      }
      if ((!ui || prompt !== undefined) && !prompt?.trim()) throw new Error('Supply a prompt or use --pi-ui');
      const env = { ...process.env };
      const sessionFile = opts.sessionFile && resolve(cwd, opts.sessionFile);
      const args: string[] = [];
      if (ui) {
        args.push('--no-extensions', '--no-skills', '--no-prompt-templates', '--no-tools',
          '-e', join(templates, 'extensions/pi/antigravity.js'), '--provider', 'yylo-antigravity', '--model', 'auto');
        if (opts.continue) args.push('--continue');
        if (prompt !== undefined) args.push('--', prompt);
        if (opts.model) env.YYLO_ANTIGRAVITY_MODEL = opts.model;
        if (opts.resume) env.YYLO_ANTIGRAVITY_SESSION = opts.resume;
        if (sessionFile) env.YYLO_ANTIGRAVITY_SESSION_FILE = sessionFile;
      } else {
        args.push(join(templates, 'services/antigravity-acp.mjs'));
        if (opts.model && opts.model !== 'auto') args.push('--model', opts.model);
        if (opts.resume) args.push('--session', opts.resume);
        if (sessionFile) args.push('--session-file', sessionFile);
      }
      const child = spawn(ui ? 'pi' : process.execPath, args, {
        cwd, env, stdio: [ui ? 'inherit' : 'pipe', 'inherit', 'inherit'],
      });
      active = child;
      try {
        process.exitCode = await new Promise<number>((done, fail) => {
          child.once('error', fail);
          child.once('close', (code, signal) => done(code ?? (signal ? 128 + constants.signals[signal] : 1)));
          child.stdin?.on('error', (error: NodeJS.ErrnoException) => {
            if (error.code !== 'EPIPE') fail(error);
          });
          child.stdin?.end(prompt);
        });
      } finally {
        active = undefined;
      }
    });
}
