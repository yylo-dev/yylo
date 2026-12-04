// Run after npm run build. Uses real loopback HTTP and an isolated tmux server.
import { renameSync } from 'node:fs';
import assert from 'node:assert/strict';
import { mkdtempSync, readFileSync, mkdirSync, writeFileSync } from 'node:fs';
import { execFileSync } from 'node:child_process';
import { setTimeout as wait } from 'node:timers/promises';
import { createServer } from 'node:net';
import { resolve } from 'node:path';
const home = mkdtempSync('/tmp/yyweb-'),
  cli = resolve('dist/bin/cli.mjs');
const socket = createServer();
await new Promise((r) => socket.listen(0, '127.0.0.1', r));
const port = socket.address().port;
socket.close();
const env = {
  HOME: home,
  TMUX_TMPDIR: home,
  PATH: process.env.PATH,
  SHELL: '/bin/sh',
  YYLO_WEB_PORT: String(port),
};
const run = (action) =>
  execFileSync(process.execPath, [cli, 'web', action], {
    env,
    cwd: home,
    encoding: 'utf8',
    timeout: 20000,
  });
const origin = 'http://127.0.0.1:' + port;
let cookie = '';
async function api(body, expected = 200, from = origin) {
  const r = await fetch(origin + '/api', {
    method: 'POST',
    headers: { connection: 'close', origin: from, cookie, 'content-type': 'application/json' },
    body: JSON.stringify(body),
  });
  const raw = await r.text();
  assert.equal(r.status, expected, raw);
  cookie = r.headers.get('set-cookie')?.split(';')[0] || cookie;
  return raw && JSON.parse(raw);
}
try {
  run('enable');
  assert.match(run('status'), /127.0.0.1/);
  await api({ op: 'list' }, 403);
  const password = readFileSync(home + '/.yylo/web/.env', 'utf8')
    .trim()
    .split('=')[1];
  await api({ op: 'login', password });
  await api({ op: 'list' }, 403, 'https://example.org');
  const folder = home + '/second folder';
  mkdirSync(folder);
  await api({ op: 'project', folder, name: 'Studio' });
  await api({ op: 'project', folder, name: 'Studio renamed' });
  for (const cwd of [home, folder]) {
    const { id } = await api({ op: 'send', mode: 'advanced', folder: cwd, prompt: 'pwd' });
    await wait(500);
    const out = await api({ op: 'read', id });
    assert.ok(out.history.includes(cwd), out.history);
    await api({ op: 'send', mode: 'simple', id, prompt: 'hello' }, 400);
  }
  const dir = home + '/.pi/agent/sessions/example';
  mkdirSync(dir, { recursive: true });
  writeFileSync(
    dir + '/sample.jsonl',
    [
      { type: 'session', cwd: folder, id: 'example' },
      { message: { role: 'user', content: 'Earlier message' } },
      {
        message: {
          role: 'assistant',
          model: 'fixture-model',
          usage: { cost: { total: 0.012 } },
          content: [{ text: 'Saved answer' }],
        },
      },
    ]
      .map((x) => JSON.stringify(x))
      .join('\n'),
  );
  assert.equal((await api({ op: 'list' })).items.length, 3);
  assert.match((await api({ op: 'read', id: 'pi-example' })).history, /Earlier message/);
  await api({ op: 'unread', id: 'pi-example' });
  run('disable');
  renameSync(dir + '/sample.jsonl', dir + '/sample.saved');
  run('enable');
  await api({ op: 'list' }, 403);
  await api({ op: 'login', password });
  const saved = await api({ op: 'list', q: 'Saved answer' });
  assert.ok(saved.projects.some((p) => p.name === 'Studio renamed'));
  assert.equal(saved.items.length, 1);
  const item = saved.items[0];
  assert.equal(item.model, 'fixture-model');
  assert.equal(item.cost, 0.012);
  assert.equal(item.unread, 1);
  assert.ok(item.last_seen);
  assert.match((await api({ op: 'read', id: item.id })).history, /Saved answer/);
  assert.equal((await api({ op: 'list', q: 'Saved answer' })).items[0].unread, 0);
  const { id } = await api({
    op: 'send',
    mode: 'simple',
    folder,
    agent: 'pi',
    prompt: 'Report the current directory',
  });
  await wait(1800);
  const out = await api({ op: 'read', id });
  assert.match(out.history, /Report the current directory/);
  console.log('Simple pane:', out.history.slice(-500));
  await api({ op: 'logout' });
  await api({ op: 'list' }, 403);
} finally {
  run('disable');
  assert.match(run('status'), /Stopped/);
  try {
    execFileSync('tmux', ['-L', 'yylo-web', 'kill-server'], { env });
  } catch {}
}
