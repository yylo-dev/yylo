import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { mkdtempSync, readFileSync, rmSync, mkdirSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { spawn } from 'node:child_process';
import { createServer } from 'node:net';
import { once } from 'node:events';
import { createHash } from 'node:crypto';
import { Store } from '../web-store.js';
import { NativeChats } from '../web-acp.js';

const fixture = resolve('scripts/test-support/web-acp-agent.mjs');
let home: string, store: Store, server: NativeChats;
beforeEach(() => {
  vi.stubEnv('YYLO_PI_ACP_BIN', fixture);
  vi.stubEnv('YYLO_ANTIGRAVITY_BIN', fixture);
  home = mkdtempSync(join(tmpdir(), 'yy-web-acp-'));
  store = new Store(home);
  store.project(home, 'Test');
  server = new NativeChats(store);
});
afterEach(() => {
  server.close();
  vi.unstubAllEnvs();
  rmSync(home, { recursive: true, force: true });
});
const call = (op: string, id: string, extra: Record<string, unknown> = {}) =>
  server.dispatch({ op, id, ...extra }, store.get(id)) as Promise<any>;
const start = async (agent = 'pi', prompt = 'hello') =>
  ((await server.dispatch({ op: 'send', agent, prompt, folder: home })) as { id: string }).id;
async function until(id: string, ready: (p: any) => boolean = (p) => !p.busy) {
  let page: any;
  await vi.waitFor(
    async () => {
      page = await call('events', id);
      expect(ready(page), JSON.stringify(page).slice(0, 600)).toBe(true);
    },
    { timeout: 5000, interval: 20 },
  );
  return page;
}

describe('native web sessions', () => {
  it.each(['pi', 'antigravity'])(
    'isolates %s project credentials across concurrent discovery and reloads on reconnect',
    async (agent) => {
      const other = join(home, 'other');
      mkdirSync(other);
      store.project(other, 'Other');
      vi.stubEnv('YY_TEST_PROJECT_KEY', 'listener');
      writeFileSync(join(home, '.env.yylo'), 'export YY_TEST_PROJECT_KEY="fixture only"\n');
      const prepare = async (folder: string) =>
        ((await server.dispatch({ op: 'prepare', agent, folder })) as { id: string }).id;
      const [first, second] = await Promise.all([prepare(home), prepare(other)]);
      const [a, b] = await Promise.all([until(first), until(second)]);
      expect(a.models.map((m: { id: string }) => m.id)).toContain('project');
      expect(b.models.map((m: { id: string }) => m.id)).not.toContain('project');
      expect(process.env.YY_TEST_PROJECT_KEY).toBe('listener');
      expect(JSON.stringify([a, b, store.get(first), store.get(second)])).not.toContain(
        'fixture only',
      );
      await call('close', first);
      writeFileSync(join(home, '.env.yylo'), 'YY_TEST_PROJECT_KEY=changed\n');
      await call('prepare', first);
      expect((await until(first)).models.map((m: { id: string }) => m.id)).not.toContain('project');
    },
  );
  it('keeps configuration parse diagnostics out of native history', async () => {
    mkdirSync(join(home, '.juno_task'));
    writeFileSync(join(home, '.juno_task', 'config.json'), '{"secret":"private fixture",bad}');
    const page = await until(await start());
    expect(page.offline).toBe(true);
    expect(JSON.stringify(page)).toContain('Cannot load the project environment');
    expect(JSON.stringify(page)).not.toContain('private fixture');
  });
  it.each(['pi', 'antigravity'])(
    'discovers %s models without sending a prompt, then reuses the chat',
    async (agent) => {
      const { id } = (await server.dispatch({ op: 'prepare', agent, folder: home })) as {
        id: string;
      };
      const ready = await until(id);
      expect(ready.events).toEqual([]);
      expect(ready.models.map((m: { id: string }) => m.id)).toEqual(['a', 'b']);
      const remote = store.get(id)?.remoteId;
      expect(remote).toBeTruthy();
      await call('send', id, { prompt: 'slow', model: 'b' });
      await until(
        id,
        (p) => p.model === 'b' && p.events.some((e: any) => e.text === 'Waiting for cancellation'),
      );
      await call('stop', id, { setupOnly: true });
      expect((await call('events', id)).busy).toBe(true);
      await call('stop', id);
      await until(id);
      expect(store.get(id)).toMatchObject({ remoteId: remote, title: 'slow', model: 'b' });
      await call('close', id);
      await call('prepare', id);
      expect((await until(id)).offline).toBe(false);
      expect(store.get(id)?.remoteId).toBe(remote);
    },
  );
  it('allows cancelling connection setup and blocks concurrent sends', async () => {
    vi.stubEnv('YY_TEST_HOLD_INIT', '1');
    const { id } = (await server.dispatch({ op: 'prepare', agent: 'pi', folder: home })) as {
      id: string;
    };
    expect(await call('events', id)).toMatchObject({ preparing: true, busy: true });
    await expect(call('send', id, { prompt: 'race' })).rejects.toThrow(/Wait/);
    await call('stop', id, { setupOnly: true });
    expect(await call('events', id)).toMatchObject({
      preparing: false,
      busy: false,
      offline: true,
    });
  });
  it('locks server ownership and recovers interrupted turns without resending', async () => {
    const owner = new Store(home, true);
    expect(() => new Store(home, true)).toThrow(/Another/);
    owner.releaseOwner();
    store.save({
      id: 'interrupted',
      transport: 'acp',
      agent: 'pi',
      folder: home,
      title: 'test',
      pane: '',
      history: '',
      activeTurn: 'turn',
      remoteId: 'saved',
    });
    server = new NativeChats(store);
    const page = await call('events', 'interrupted');
    expect(page).toMatchObject({
      offline: true,
      busy: false,
      permissions: [],
      events: [{ type: 'error', turnId: 'turn' }],
    });
    expect(store.get('interrupted')?.remoteId).toBe('saved');
  });
  it.each(['pi', 'antigravity'])(
    'streams %s, changes model and restores without replay',
    async (agent) => {
      const id = await start(agent, 'malformed');
      const page = await until(id);
      expect(JSON.stringify(page)).toContain(agent + '-test');
      expect(JSON.stringify(page)).not.toContain('PRIVATE');
      expect(page.events.map((e: any) => e.type)).toEqual([
        'user',
        'tool',
        'tool',
        'assistant',
        'usage',
        'status',
      ]);
      expect(page.events[2].toolCall).toMatchObject({
        title: 'Edit greeting',
        status: 'completed',
      });
      expect(store.list('').items[0]).toMatchObject({ transport: 'acp', cost: 0.02 });
      const after = page.events.at(-1).seq;
      await call('close', id);
      server = new NativeChats(store);
      expect((await call('events', id)).offline).toBe(true);
      const waiting = call('events', id, { after, wait: true });
      await call('send', id, { prompt: 'next', model: 'b' });
      expect((await waiting).events[0].seq).toBe(after + 1);
      expect((await until(id)).model).toBe('b');
      const replay = await call('events', id, { after });
      expect(JSON.stringify(replay)).not.toMatch(/REPLAY|malformed/);
      expect(replay.events.at(-1).text).toBe('end_turn');
    },
  );
  it('scopes permission replies, rejects stale and persistent decisions and cancels concurrent turns', async () => {
    const a = await start('pi', 'permission'),
      b = await start('antigravity', 'permission');
    const pending = async (id: string) =>
      (await until(id, (p) => p.permissions.length === 1)).permissions[0].requestId;
    const first = await pending(a),
      second = await pending(b);
    await expect(call('send', a, { prompt: 'again' })).rejects.toThrow(/Wait/);
    await expect(call('permission', b, { requestId: first, optionId: 'yes' })).rejects.toThrow();
    await expect(call('permission', a, { requestId: first, optionId: 'always' })).rejects.toThrow();
    await call('permission', a, { requestId: first, optionId: 'yes' });
    await call('permission', b, { requestId: second, optionId: 'no' });
    await expect(call('permission', a, { requestId: first, optionId: 'yes' })).rejects.toThrow();
    expect(JSON.stringify(await until(a))).toContain('Decision yes');
    expect(JSON.stringify(await until(b))).toContain('Decision no');
    await call('send', a, { prompt: 'permission' });
    await pending(a);
    await call('stop', a);
    const page = await until(a);
    expect(page.permissions).toEqual([]);
    expect(page.events.at(-1).text).toBe('cancelled');
  });
  it('bounds replay, retains paged large details and rejects cross-chat access', async () => {
    const id = await start('pi', 'large');
    const page = await until(id);
    expect(JSON.stringify(page).length).toBeLessThan(16384);
    const seq = page.events.find((e: any) => e.truncated).seq;
    const first = await call('detail', id, { seq, offset: 0 });
    expect(first.next).toBe(32768);
    expect((await call('detail', id, { seq, offset: first.next })).text).toBe('x'.repeat(32768));
    for (let i = 0; i < 105; i++)
      server.journal.append(id, 'test', { type: 'status', text: String(i) });
    const recent = await call('events', id);
    expect(recent.events).toHaveLength(100);
    expect(recent.more).toBe(true);
    expect((await call('events', id, { before: recent.events[0].seq })).events.at(-1).seq).toBe(
      recent.events[0].seq - 1,
    );
    const other = await start();
    await expect(call('detail', other, { seq })).rejects.toThrow();
    await expect(call('send', id, { agent: 'antigravity', prompt: 'switch' })).rejects.toThrow();
  });
  it('reports missing executables and crashes without persisting stderr', async () => {
    const id = await start('pi', 'crash');
    const page = await until(id);
    expect(page.events.at(-1).type).toBe('error');
    expect(JSON.stringify(page)).not.toContain('PRIVATE');
    vi.stubEnv('YYLO_PI_ACP_BIN', join(home, 'missing'));
    expect((await until(await start())).events.at(-1).text).toContain('pi-acp');
  });
  it('enforces HTTP login and origin before native operations', async () => {
    const listener = createServer().listen(0, '127.0.0.1');
    await once(listener, 'listening');
    const port = (listener.address() as { port: number }).port;
    listener.close();
    const origin = 'http://127.0.0.1:' + port;
    const dir = join(home, 'http');
    const child = spawn(
      process.execPath,
      ['--import', 'tsx', '-e', "require('./src/cli/commands/web.ts').web('serve')"],
      {
        env: { ...process.env, YYLO_WEB_HOME: dir, YYLO_WEB_PORT: String(port) },
        stdio: ['ignore', 'pipe', 'inherit'],
      },
    );
    try {
      await once(child.stdout, 'data');
      const shell = await fetch(origin);
      const html = await shell.text();
      expect(html).toContain('<script src="/native.js">');
      const script = html.split('<script>')[1]!.split('</script>')[0]!;
      const hash = createHash('sha256').update(script).digest('base64');
      expect(shell.headers.get('content-security-policy')).toContain(
        "script-src 'self' 'sha256-" + hash + "'",
      );
      const asset = await fetch(origin + '/native.js');
      expect(asset.headers.get('content-type')).toContain('javascript');
      expect(new Function((await asset.text()) + ';return typeof YYNative.connect')()).toBe(
        'function',
      );
      const post = (body: unknown, cookie = '', from = origin) =>
        fetch(origin + '/api', {
          method: 'POST',
          headers: { origin: from, cookie, 'content-type': 'application/json' },
          body: JSON.stringify(body),
        });
      const request = { op: 'send', transport: 'acp', agent: 'pi', prompt: 'hello' };
      expect((await post(request)).status).toBe(403);
      const password = readFileSync(join(dir, '.env'), 'utf8').trim().slice(9);
      const cookie = (await post({ op: 'login', password })).headers
        .get('set-cookie')!
        .split(';')[0]!;
      expect((await post(request, cookie, 'https://invalid.example')).status).toBe(403);
      const { id } = (await (await post(request, cookie)).json()) as { id: string };
      expect(id).toBeTruthy();
      await post({ op: 'logout' }, cookie);
      expect((await post({ op: 'events', id }, cookie)).status).toBe(403);
    } finally {
      if (child.exitCode === null) {
        child.kill();
        await once(child, 'exit');
      }
    }
  }, 12000);
});

it('persists choice order and agent independently of background activity and search', () => {
  store.project('/second', 'AAA');
  store.choose('/second', 'shell', 'legacy');
  store.choose(home, 'antigravity', 'acp');
  store.save({
    id: 'other',
    folder: '/second',
    title: 'reply',
    agent: 'pi',
    pane: '',
    history: '',
  });
  expect(new Store(home).list('missing').projects).toEqual([
    { folder: home, name: 'Test', agent: 'antigravity', transport: 'acp' },
    { folder: '/second', name: 'AAA', agent: 'shell', transport: 'legacy' },
  ]);
});
it.each(['-1', '1.5', '86401', 'NaN'])('rejects invalid grace %s', (value) => {
  vi.stubEnv('YYLO_WEB_ACP_IDLE_SECONDS', value);
  expect(() => new NativeChats(store)).toThrow(/IDLE_SECONDS/);
});
it.each(['pi', 'antigravity'])(
  'sleeps after discovery and turns, restores %s without replay',
  async (agent) => {
    vi.stubEnv('YYLO_WEB_ACP_IDLE_SECONDS', '0');
    const log = join(home, 'methods');
    vi.stubEnv('YY_TEST_METHOD_LOG', log);
    server = new NativeChats(store);
    const { id } = (await server.dispatch({ op: 'prepare', folder: home, agent })) as {
      id: string;
    };
    const sleeping = await until(id, (p) => p.sleeping);
    expect(sleeping).toMatchObject({
      offline: true,
      canResume: true,
      models: [{ id: 'a' }, { id: 'b' }],
    });
    const remote = store.get(id)?.remoteId;
    await call('send', id, { prompt: 'first', model: 'b' });
    await until(id, (p) => p.sleeping);
    await call('send', id, { prompt: 'second' });
    const page = await until(id, (p) => p.sleeping);
    expect(page.model).toBe('b');
    expect(store.get(id)?.remoteId).toBe(remote);
    expect(JSON.stringify(page)).not.toContain('REPLAY');
    const methods = readFileSync(log, 'utf8')
      .trim()
      .split('\n')
      .filter((m) => /^session\/(new|resume|load|prompt)$/.test(m));
    const restore = agent === 'pi' ? 'session/load' : 'session/resume';
    expect(methods).toEqual(['session/new', restore, 'session/prompt', restore, 'session/prompt']);
  },
);
it.skipIf(process.platform === 'win32')(
  'releases the idle process group including stubborn descendants',
  async () => {
    vi.stubEnv('YYLO_WEB_ACP_IDLE_SECONDS', '1');
    server = new NativeChats(store);
    const id = await start('pi', 'child');
    const page = await until(id);
    expect(page.offline).toBe(false);
    const pids = page.events
      .find((e: any) => e.type === 'assistant')
      .text.split(',')
      .map(Number);
    expect(pids).toHaveLength(2);
    for (const pid of pids) process.kill(pid, 0);
    const wake = await call('events', id, { after: page.events.at(-1).seq, wait: true });
    expect(wake.sleeping).toBe(true);
    await vi.waitFor(
      () => {
        for (const pid of pids) expect(() => process.kill(pid, 0)).toThrow(/ESRCH/);
      },
      { timeout: 5000 },
    );
  },
  10000,
);

it('does not apply immediate idle release during an active permission request', async () => {
  vi.stubEnv('YYLO_WEB_ACP_IDLE_SECONDS', '0');
  server = new NativeChats(store);
  const id = await start('pi', 'permission');
  const pending = await until(id, (p) => !!p.permissions.length);
  expect(pending).toMatchObject({ busy: true, offline: false, sleeping: false });
  await call('permission', id, { requestId: pending.permissions[0].requestId, optionId: '' });
  await until(id, (p) => p.sleeping);
});

it('keeps audio out of history pages and restores voice turns without replay', async () => {
  vi.stubEnv('YYLO_WEB_ACP_IDLE_SECONDS', '0');
  server = new NativeChats(store);
  const voice = {
    seconds: 1,
    mimeType: 'audio/mp4' as const,
    bytes: Buffer.from('private synthetic audio'),
  };
  const b = { op: 'send', agent: 'antigravity', folder: home, prompt: '' };
  const { id } = (await server.dispatch(b, undefined, undefined, voice)) as { id: string };
  const page = await until(id, (p) => p.sleeping);
  const seq = page.events.find((e: any) => e.type === 'voice').seq;
  expect(JSON.stringify(page)).toContain('Received audio/mp4 23 bytes · voice only');
  expect(JSON.stringify(page)).not.toContain(voice.bytes.toString('base64'));
  expect(Buffer.from(server.journal.voice(id, seq)!.bytes)).toEqual(voice.bytes);
  expect(server.journal.voice('other', seq)).toBeUndefined();
  await server.dispatch({ ...b, prompt: 'caption' }, store.get(id), undefined, voice);
  const next = await until(id, (p) => p.sleeping);
  expect(JSON.stringify(next)).toContain('23 bytes · caption');
  expect(next.events.filter((e: any) => e.type === 'voice')).toHaveLength(2);
});
it('rejects Pi and rechecks advertised audio after reconnect before storing a recording', async () => {
  const voice = { seconds: 1, mimeType: 'audio/webm' as const, bytes: Buffer.from('private') };
  const b = { op: 'send', folder: home, prompt: '' };
  await expect(server.dispatch({ ...b, agent: 'pi' }, undefined, undefined, voice)).rejects.toThrow(
    /Antigravity/,
  );
  const id = await start('antigravity');
  await until(id);
  await call('close', id);
  vi.stubEnv('YY_TEST_NO_AUDIO', '1');
  await expect(
    server.dispatch({ ...b, agent: 'antigravity' }, undefined, undefined, voice),
  ).rejects.toThrow(/advertise audio/);
  expect(store.list('').items).toHaveLength(1);
  await expect(server.dispatch(b, store.get(id), undefined, voice)).rejects.toThrow(
    /advertise audio/,
  );
  expect((await call('events', id)).events.some((e: any) => e.type === 'voice')).toBe(false);
});
