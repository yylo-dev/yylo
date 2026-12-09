import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { spawnSync } from 'node:child_process';
import { Antigravity } from '../../templates/services/antigravity-acp.mjs';

const service = resolve('src/templates/services/antigravity-acp.mjs');
const extension = resolve('src/templates/extensions/pi/antigravity.js');
const fixture = `#!/usr/bin/env node
const fs = require('node:fs');
const send = frame => console.log(JSON.stringify({jsonrpc:'2.0', ...frame}));
if (process.argv.slice(2).join(' ') !== 'acp') process.exit(4);
const update = (sessionUpdate,text,sessionId='abc') => send({method:'session/update',
  params:{sessionId,update:{sessionUpdate,content:{type:'text',text}}}});
let turn;
require('node:readline').createInterface({input:process.stdin}).on('line', line => {
  fs.appendFileSync(process.env.ACP_LOG, line+'\\n');
  const {id,method,params}=JSON.parse(line);
  if(method==='initialize') return send({id,result:{protocolVersion:1}});
  if(method==='session/load') update('agent_message_chunk','old transcript');
  if(['session/load','session/new'].includes(method)) return send({id,result:{
    sessionId:'abc',configOptions:[{category:'model',id:'selector'}]}});
  if(method==='session/prompt'){
    turn=id;
    const text=params.prompt[0].text;
    if(text==='broken') return console.log('malformed');
    if(text==='failure') return send({id,error:{code:-32000,message:'sign in'}});
    if(text==='hang') return update('agent_message_chunk','started');
    if(text==='hello pty') {
      update('agent_message_chunk','π done');
      return send({id:turn,result:{stopReason:'end_turn'}});
    }
    update('agent_message_chunk','wrong','other');
    update('agent_thought_chunk','private');
    update('agent_message_chunk','π');
    return send({id:'approval',method:'session/request_permission',params:{
      sessionId:'abc',toolCall:{title:'test'},options:[{kind:'allow_once',optionId:'once'}]}});
  }
  if(id==='approval'){
    update('agent_message_chunk',' done');
    return send({id:turn,result:{stopReason:'end_turn'}});
  }
  if(method==='session/cancel') return process.exit(0);
  send({id,result:{}});
});
`;

describe('Antigravity ACP', () => {
  let dir: string, env: NodeJS.ProcessEnv;
  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), 'yy-acy-'));
    const bin = join(dir, 'fake agy');
    writeFileSync(bin, fixture, { mode: 0o755 });
    env = { ...process.env, YYLO_ANTIGRAVITY_BIN: bin, ACP_LOG: join(dir, 'log') };
  });
  afterEach(() => rmSync(dir, { recursive: true, force: true }));
  const frames = () =>
    readFileSync(env.ACP_LOG!, 'utf8')
      .trim()
      .split('\n')
      .map((line) => JSON.parse(line));
  const run = (input: string, ...args: string[]) =>
    spawnSync(process.execPath, [service, ...args], {
      cwd: dir,
      env,
      input,
      encoding: 'utf8',
      timeout: 5000,
    });

  it('loads, selects model, streams only current assistant text and fails closed on permission', () => {
    const prompt = '  $(literal)\nnext\n';
    const result = run(prompt, '--session', 'abc', '--model', 'flash', '--session-file', 'sid');
    expect(result.status, result.stderr).toBe(0);
    expect(result.stdout).toBe('π done');
    expect(readFileSync(join(dir, 'sid'), 'utf8')).toBe('abc\n');
    expect(frames().map((f) => f.method)).toEqual([
      'initialize',
      'session/load',
      'session/set_config_option',
      'session/prompt',
      undefined,
    ]);
    expect(frames()[2].params).toEqual({ sessionId: 'abc', configId: 'selector', value: 'flash' });
    expect(frames()[3].params.prompt).toEqual([{ type: 'text', text: prompt }]);
    expect(frames()[4].result.outcome).toEqual({ outcome: 'cancelled' });
  });

  it.each([
    ['failure', '--login'],
    ['broken', 'ACP'],
  ])('reports %s on stderr', (prompt, diagnostic) => {
    const result = run(prompt);
    expect(result.status).toBe(1);
    expect(result.stdout).toBe('');
    expect(result.stderr).toContain(diagnostic);
  });

  it('keeps one session for consecutive turns, supports one-time grants and cancels an active turn', async () => {
    const { vi } = await import('vitest');
    vi.stubEnv('YYLO_ANTIGRAVITY_BIN', env.YYLO_ANTIGRAVITY_BIN);
    vi.stubEnv('ACP_LOG', env.ACP_LOG);
    const client = new Antigravity({ cwd: dir, permission: async () => 'once' });
    try {
      await client.prompt([{ type: 'text', text: 'first' }], () => {});
      const controller = new AbortController();
      await expect(
        client.prompt(
          [{ type: 'text', text: 'hang' }],
          () => controller.abort(),
          controller.signal,
        ),
      ).rejects.toThrow('cancelled');
      await vi.waitFor(() => expect(frames().at(-1).method).toBe('session/cancel'));
      expect(frames().filter((f) => f.method === 'session/new')).toHaveLength(1);
      expect(frames().find((f) => f.id === 'approval').result.outcome).toEqual({
        outcome: 'selected',
        optionId: 'once',
      });
    } finally {
      client.close();
      vi.unstubAllEnvs();
    }
  });

  it.skipIf(spawnSync('pi', ['--version']).status !== 0)(
    'runs the real Pi provider against isolated ACP without injecting history or tools',
    () => {
      const pi = (...args: string[]) =>
        spawnSync(
          'pi',
          [
            '--no-extensions',
            '--no-tools',
            '--no-skills',
            '--no-prompt-templates',
            '-e',
            extension,
            '--provider',
            'yylo-antigravity',
            '--model',
            'auto',
            '-p',
            ...args,
          ],
          {
            cwd: dir,
            env: {
              PATH: env.PATH,
              ACP_LOG: env.ACP_LOG,
              YYLO_ANTIGRAVITY_BIN: env.YYLO_ANTIGRAVITY_BIN,
              HOME: dir,
              PI_CODING_AGENT_DIR: dir,
              PI_SKIP_VERSION_CHECK: '1',
            },
            encoding: 'utf8',
            timeout: 15000,
          },
        );
      const result = pi('hello');
      expect(result.status, result.stderr).toBe(0);
      const continued = pi('--continue', 'second');
      expect(continued.status, continued.stderr).toBe(0);
      expect(continued.stdout.trim()).toBe('π done');
      expect(frames().find((f) => f.method === 'session/load').params.sessionId).toBe('abc');
      expect(frames().findLast((f) => f.method === 'session/prompt').params.prompt).toEqual([
        { type: 'text', text: 'second' },
      ]);
      expect(result.stdout.trim()).toBe('π done');
      expect(frames().find((f) => f.method === 'session/prompt').params.prompt).toEqual([
        { type: 'text', text: 'hello' },
      ]);
      expect(frames().find((f) => f.id === 'approval').result.outcome).toEqual({
        outcome: 'cancelled',
      });
    },
    20000,
  );

  it('auto-exits Pi extension on non-aborted completion, captures errors, and stays open on abort or manual mode', async () => {
    const { vi } = await import('vitest');
    vi.doMock('@mariozechner/pi-ai', () => ({
      createAssistantMessageEventStream: () => ({ push() {}, end() {} }),
    }));
    try {
      const { default: registerAntigravity } = await import('../../templates/extensions/pi/antigravity.js');
      const capturePath = join(dir, 'capture.json');

      const setup = () => {
        const handlers = new Map<string, Array<(...args: any[]) => any>>();
        const piApi = {
          on(event: string, fn: (...args: any[]) => any) {
            const list = handlers.get(event) ?? [];
            list.push(fn);
            handlers.set(event, list);
          },
          appendEntry() {},
          registerProvider() {},
        };
        registerAntigravity(piApi);
        const shutdown = vi.fn().mockResolvedValue(undefined);
        const ctx = {
          cwd: dir,
          hasUI: true,
          sessionManager: { getBranch: () => [] },
          shutdown,
        };
        for (const fn of handlers.get('session_start') ?? []) fn({}, ctx);
        return {
          emit: (event: string, payload: any) => {
            for (const fn of handlers.get(event) ?? []) fn(payload, ctx);
          },
          shutdown,
        };
      };

      vi.stubEnv('YYLO_ANTIGRAVITY_AUTO_EXIT', '1');
      vi.stubEnv('YYLO_ANTIGRAVITY_SESSION', 'acp-sess-1');
      vi.stubEnv('YYLO_ANTIGRAVITY_CAPTURE_FILE', capturePath);
      vi.stubEnv('YYLO_ANTIGRAVITY_SHUTDOWN_DELAY_MS', '10');

      const ok = setup();
      ok.emit('agent_end', {
        messages: [{ role: 'assistant', stopReason: 'stop', content: [{ type: 'text', text: 'RAW_YGL_OK' }] }],
      });
      await vi.waitFor(() => expect(ok.shutdown).toHaveBeenCalledTimes(1));
      expect(JSON.parse(readFileSync(capturePath, 'utf8'))).toMatchObject({
        type: 'result',
        subtype: 'success',
        is_error: false,
        result: 'RAW_YGL_OK',
        session_id: 'acp-sess-1',
      });

      const errRun = setup();
      errRun.emit('agent_end', {
        messages: [{ role: 'assistant', stopReason: 'error', content: [], errorMessage: 'auth required' }],
      });
      await vi.waitFor(() => expect(errRun.shutdown).toHaveBeenCalledTimes(1));
      expect(JSON.parse(readFileSync(capturePath, 'utf8'))).toMatchObject({
        type: 'result',
        subtype: 'error',
        is_error: true,
        error: 'auth required',
        session_id: 'acp-sess-1',
      });

      const abortedRun = setup();
      abortedRun.emit('agent_end', {
        messages: [{ role: 'assistant', stopReason: 'aborted', content: [] }],
      });
      await new Promise((r) => setTimeout(r, 40));
      expect(abortedRun.shutdown).not.toHaveBeenCalled();

      vi.stubEnv('YYLO_ANTIGRAVITY_AUTO_EXIT', '');
      const manualRun = setup();
      manualRun.emit('agent_end', {
        messages: [{ role: 'assistant', stopReason: 'stop', content: [{ type: 'text', text: 'stay' }] }],
      });
      await new Promise((r) => setTimeout(r, 40));
      expect(manualRun.shutdown).not.toHaveBeenCalled();
    } finally {
      vi.unstubAllEnvs();
      vi.doUnmock('@mariozechner/pi-ai');
    }
  });

  it('supports --thinking, --additional-args, and --live mode in antigravity.py', () => {
    const pyService = resolve('src/templates/services/antigravity.py');
    const direct = spawnSync(
      'python3',
      [
        pyService,
        '-p',
        'hello direct',
        '-m',
        'flash',
        '--thinking',
        'high',
        '--additional-args=--no-prompt-templates',
        '--cd',
        dir,
      ],
      { env, encoding: 'utf8', timeout: 5000 },
    );
    expect(direct.status, direct.stderr).toBe(0);
    expect(direct.stdout).toBe('π done');

    const fakePi = join(dir, 'pi');
    const piCapture = join(dir, 'pi-capture.json');
    const piLog = join(dir, 'pi-invoked.json');
    const sessionDir = join(dir, 'pi-sessions');
    writeFileSync(
      fakePi,
      `#!/usr/bin/env node
      const fs = require('node:fs');
      fs.writeFileSync(${JSON.stringify(piLog)}, JSON.stringify({
        args: process.argv.slice(2),
        autoExit: process.env.YYLO_ANTIGRAVITY_AUTO_EXIT ?? null,
        model: process.env.YYLO_ANTIGRAVITY_MODEL ?? null,
        session: process.env.YYLO_ANTIGRAVITY_SESSION ?? null,
        captureFile: process.env.YYLO_ANTIGRAVITY_CAPTURE_FILE ?? null,
      }));
      if (process.env.YYLO_ANTIGRAVITY_CAPTURE_FILE) {
        fs.writeFileSync(process.env.YYLO_ANTIGRAVITY_CAPTURE_FILE, JSON.stringify({
          type: 'result',
          subtype: process.env.FAKE_PI_ERROR === '1' ? 'error' : 'success',
          is_error: process.env.FAKE_PI_ERROR === '1',
          result: 'live ok',
          session_id: 'acp-live-1',
        }));
      }
      `,
      { mode: 0o755 },
    );

    const liveOk = spawnSync(
      'python3',
      [
        pyService,
        '-p',
        'hello live',
        '-m',
        'gemini-4-neon-high',
        '--resume',
        'acp-live-1',
        '--live',
        '--cd',
        dir,
        '--thinking',
        'high',
        `--additional-args=--session-dir ${sessionDir}`,
      ],
      {
        env: {
          ...env,
          PATH: `${dir}:${env.PATH}`,
          JUNO_SUBAGENT_CAPTURE_PATH: piCapture,
        },
        encoding: 'utf8',
        timeout: 5000,
      },
    );
    expect(liveOk.status, liveOk.stderr).toBe(0);
    const invoked = JSON.parse(readFileSync(piLog, 'utf8'));
    expect(invoked.autoExit).toBe('1');
    expect(invoked.model).toBe('gemini-4-neon-high');
    expect(invoked.session).toBe('acp-live-1');
    expect(invoked.captureFile).toBe(piCapture);
    expect(invoked.args).toContain(extension);
    expect(invoked.args).toContain('--session-dir');
    expect(invoked.args).toContain(sessionDir);
    expect(invoked.args.slice(-2)).toEqual(['--', 'hello live']);
    expect(JSON.parse(readFileSync(piCapture, 'utf8'))).toMatchObject({
      result: 'live ok',
      session_id: 'acp-live-1',
      is_error: false,
    });

    const liveError = spawnSync(
      'python3',
      [pyService, '-p', 'fail live', '--live', '--cd', dir],
      {
        env: {
          ...env,
          PATH: `${dir}:${env.PATH}`,
          FAKE_PI_ERROR: '1',
        },
        encoding: 'utf8',
        timeout: 5000,
      },
    );
    expect(liveError.status).toBe(1);
  });

  it.skipIf(spawnSync('pi', ['--version']).status !== 0 || process.platform === 'win32')(
    'auto-exits real Pi interactive TUI in a PTY after completing an ACP turn',
    () => {
      const sessionDir = join(dir, 'pty-sessions');
      const sessionFile = join(dir, 'pty-acp.txt');
      const captureFile = join(dir, 'pty-capture.json');
      const runner = `
import os, pty, select, subprocess, sys, time
cmd = [
  "pi", "--no-extensions", "--no-skills", "--no-prompt-templates", "--no-tools",
  "-e", ${JSON.stringify(extension)},
  "--provider", "yylo-antigravity", "--model", "auto",
  "--session-dir", ${JSON.stringify(sessionDir)},
  "--", "hello pty"
]
master, slave = pty.openpty()
proc = subprocess.Popen(cmd, cwd=${JSON.stringify(dir)}, stdin=slave, stdout=slave, stderr=slave, close_fds=True)
os.close(slave)
output = bytearray()
deadline = time.monotonic() + 18.0
while time.monotonic() < deadline:
  r, _, _ = select.select([master], [], [], 0.1)
  if r:
    try:
      data = os.read(master, 4096)
      if not data:
        break
      output.extend(data)
    except OSError:
      break
  if proc.poll() is not None:
    break
os.close(master)
if proc.poll() is None:
  try:
    proc.wait(timeout=max(0.5, deadline - time.monotonic()))
  except subprocess.TimeoutExpired:
    proc.kill()
    proc.wait()
    sys.stderr.write(output.decode("utf-8", "replace"))
    sys.exit(124)
if proc.returncode != 0:
  sys.stderr.write(output.decode("utf-8", "replace"))
sys.exit(proc.returncode)
`;
      const result = spawnSync('python3', ['-c', runner], {
        cwd: dir,
        env: {
          PATH: env.PATH,
          ACP_LOG: env.ACP_LOG,
          YYLO_ANTIGRAVITY_BIN: env.YYLO_ANTIGRAVITY_BIN,
          YYLO_ANTIGRAVITY_AUTO_EXIT: '1',
          YYLO_ANTIGRAVITY_SESSION_FILE: sessionFile,
          YYLO_ANTIGRAVITY_CAPTURE_FILE: captureFile,
          YYLO_ANTIGRAVITY_SHUTDOWN_DELAY_MS: '50',
          HOME: dir,
          PI_CODING_AGENT_DIR: dir,
          PI_SKIP_VERSION_CHECK: '1',
          TERM: 'xterm-256color',
        },
        encoding: 'utf8',
        timeout: 22000,
      });
      expect(result.status, result.stderr).toBe(0);
      expect(readFileSync(sessionFile, 'utf8')).toBe('abc\n');
      expect(readdirSync(sessionDir).some((file) => file.endsWith('.jsonl'))).toBe(true);
      expect(JSON.parse(readFileSync(captureFile, 'utf8'))).toMatchObject({
        type: 'result',
        subtype: 'success',
        is_error: false,
        result: 'π done',
        session_id: 'abc',
      });
    },
    25000,
  );
});
