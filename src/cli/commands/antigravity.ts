import { spawn, type ChildProcess } from 'node:child_process';
import { closeSync, openSync } from 'node:fs';
import { mkdir, mkdtemp, readFile, rm } from 'node:fs/promises';
import { constants, tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { text } from 'node:stream/consumers';
import type { Command } from 'commander';

let active: ChildProcess | undefined;

export function forwardAntigravitySignal(signal: NodeJS.Signals): boolean {
  return active?.kill(signal) ?? false;
}

function parsePositiveIterations(raw: unknown): number {
  if (typeof raw === 'number') {
    if (Number.isInteger(raw) && raw >= 1) return raw;
    throw new Error('--max-iterations must be a positive integer');
  }
  const textValue = String(raw).trim();
  if (!/^[1-9]\d*$/.test(textValue)) {
    throw new Error('--max-iterations must be a positive integer');
  }
  const parsed = Number.parseInt(textValue, 10);
  if (!Number.isSafeInteger(parsed) || parsed < 1) {
    throw new Error('--max-iterations must be a positive integer');
  }
  return parsed;
}

async function captureReportedError(capturePath: string): Promise<boolean> {
  try {
    const raw = await readFile(capturePath, 'utf8');
    if (!raw.trim()) return false;
    const parsed = JSON.parse(raw) as { is_error?: unknown; subtype?: unknown };
    return parsed.is_error === true || parsed.subtype === 'error';
  } catch {
    return false;
  }
}

function openLiveTtyStdin(): number | undefined {
  if (!process.stdout.isTTY || process.stdin.isTTY) return undefined;
  try {
    return openSync('/dev/tty', 'r');
  } catch {
    return undefined;
  }
}

export function configureAntigravityCommand(program: Command, templates: string): Command {
  return program.command('antigravity')
    .description('Stream an Antigravity ACP answer to stdout (ygg), or open Pi as its UI (ygl)')
    .argument('[prompt...]', 'Literal prompt text')
    .option('-p, --prompt [text]', 'Prompt text, or read stdin when omitted')
    .option('-f, --prompt-file <path>', 'Read the prompt from a UTF-8 file')
    .option('-w, --cwd <path>', 'Agent working directory')
    .option('-m, --model <id>', 'Antigravity model ID (default: agent choice)')
    .option('-i, --max-iterations <count>', 'Maximum iterations to run (positive integer; implies --auto-exit in Pi UI)')
    .option('-r, --resume <id>', 'Load an ACP session by ID')
    .option('--session-file <path>', 'Write the ACP session ID to this file')
    .option('--session-dir <path>', 'Directory for Pi session JSONL transcripts (Pi UI only)')
    .option('--pi-ui', 'Launch Pi with the bundled Antigravity provider')
    .option('--live', 'Alias for --pi-ui')
    .option('--auto-exit', 'Exit Pi UI automatically after completing a prompt (default when a prompt is provided)')
    .option('--no-auto-exit', 'Keep Pi UI open interactively after completing a prompt')
    .option('--continue', 'Continue the latest Pi session in this directory (Pi UI only)')
    .addHelpText('after', `
Install the official agent CLI and sign in with agy acp --login.
Set YYLO_ANTIGRAVITY_BIN if agy resolves to the editor. Pi UI also requires pi.
Direct mode declines permission requests. Use Pi for interactive approvals.
Bare ygl stays interactive; passing a prompt, -i, or --auto-exit auto-exits Pi on completion.

  yy antigravity "Explain the failing test"
  ygg -f request.txt --session-file session.txt
  ygl
  ygl -i 1 -f request.md --session-dir .yylo/pi-sessions --session-file session.txt
  yy antigravity --live --no-auto-exit "Review my changes"

For YYLO orchestration and structured output, use yy -s antigravity -p "..." or yy -s antigravity --live -p "...".`)
    .action(async (words: string[], _local, command: Command) => {
      const opts = command.optsWithGlobals();
      const ui = Boolean(opts.piUi || opts.live);
      const autoExitSource = command.getOptionValueSource('autoExit');
      const explicitAutoExit = autoExitSource === 'cli';
      if (opts.executionEnvelope) throw new Error('Use -s antigravity for --execution-envelope');
      if (opts.continue && (!ui || opts.resume)) throw new Error('--continue requires Pi UI without --resume');
      if (opts.sessionDir !== undefined && !ui) throw new Error('--session-dir requires Pi UI');
      if (explicitAutoExit && !ui) throw new Error('--auto-exit and --no-auto-exit require Pi UI');
      if ([words.length > 0, opts.prompt !== undefined, opts.promptFile !== undefined].filter(Boolean).length > 1) {
        throw new Error('Supply one prompt source');
      }
      const maxIterations = opts.maxIterations !== undefined ? parsePositiveIterations(opts.maxIterations) : undefined;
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
      if (maxIterations !== undefined && prompt === undefined) {
        throw new Error('--max-iterations requires a prompt');
      }
      const autoExit = ui
        ? (explicitAutoExit ? opts.autoExit === true : (prompt !== undefined || maxIterations !== undefined))
        : false;
      if (ui && maxIterations !== undefined && maxIterations > 1 && !autoExit) {
        throw new Error('--no-auto-exit cannot be combined with multiple iterations');
      }

      const sessionFile = opts.sessionFile && resolve(cwd, opts.sessionFile);
      const sessionDir = opts.sessionDir !== undefined ? resolve(cwd, opts.sessionDir) : undefined;
      if (ui && sessionDir) {
        await mkdir(sessionDir, { recursive: true });
      }

      const iterations = maxIterations ?? 1;
      for (let iteration = 0; iteration < iterations; iteration += 1) {
        const env: NodeJS.ProcessEnv = { ...process.env };
        const args: string[] = [];
        let tempCaptureDir: string | undefined;
        let capturePath: string | undefined;
        let ttyStdinFd: number | undefined;

        if (ui) {
          args.push('--no-extensions', '--no-skills', '--no-prompt-templates', '--no-tools',
            '-e', join(templates, 'extensions/pi/antigravity.js'), '--provider', 'yylo-antigravity', '--model', 'auto');
          if (sessionDir) args.push('--session-dir', sessionDir);
          if (opts.continue) args.push('--continue');
          if (prompt !== undefined) args.push('--', prompt);
          if (opts.model) env.YYLO_ANTIGRAVITY_MODEL = opts.model;
          if (opts.resume) env.YYLO_ANTIGRAVITY_SESSION = opts.resume;
          if (sessionFile) env.YYLO_ANTIGRAVITY_SESSION_FILE = sessionFile;
          if (autoExit) {
            env.YYLO_ANTIGRAVITY_AUTO_EXIT = '1';
            if (env.YYLO_ANTIGRAVITY_CAPTURE_FILE?.trim()) {
              capturePath = env.YYLO_ANTIGRAVITY_CAPTURE_FILE.trim();
            } else {
              tempCaptureDir = await mkdtemp(join(tmpdir(), 'yy-antigravity-capture-'));
              capturePath = join(tempCaptureDir, 'capture.json');
              env.YYLO_ANTIGRAVITY_CAPTURE_FILE = capturePath;
            }
          } else {
            delete env.YYLO_ANTIGRAVITY_AUTO_EXIT;
          }
          ttyStdinFd = openLiveTtyStdin();
        } else {
          args.push(join(templates, 'services/antigravity-acp.mjs'));
          if (opts.model && opts.model !== 'auto') args.push('--model', opts.model);
          if (opts.resume) args.push('--session', opts.resume);
          if (sessionFile) args.push('--session-file', sessionFile);
        }

        const child = spawn(ui ? 'pi' : process.execPath, args, {
          cwd,
          env,
          stdio: [ui ? (ttyStdinFd ?? 'inherit') : 'pipe', 'inherit', 'inherit'],
        });
        active = child;
        let exitCode = 1;
        try {
          exitCode = await new Promise<number>((done, fail) => {
            child.once('error', fail);
            child.once('close', (code, signal) => done(code ?? (signal ? 128 + constants.signals[signal] : 1)));
            child.stdin?.on('error', (error: NodeJS.ErrnoException) => {
              if (error.code !== 'EPIPE') fail(error);
            });
            child.stdin?.end(prompt);
          });
          if (ui && autoExit && exitCode === 0 && capturePath && await captureReportedError(capturePath)) {
            exitCode = 1;
          }
        } finally {
          active = undefined;
          if (ttyStdinFd !== undefined) {
            try {
              closeSync(ttyStdinFd);
            } catch {
              // Ignore close errors.
            }
          }
          if (tempCaptureDir) {
            await rm(tempCaptureDir, { recursive: true, force: true }).catch(() => {});
          }
        }

        process.exitCode = exitCode;
        if (exitCode !== 0) break;
      }
    });
}
