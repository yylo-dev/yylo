import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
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
});
