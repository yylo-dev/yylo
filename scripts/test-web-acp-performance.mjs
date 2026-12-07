// Exercise the built browser and server over loopback. Timing budgets are diagnostic.
// Correctness failures (lost events, unbounded replay or missing controls) fail the run.
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { createServer } from 'node:net';
import { cpus, platform, arch, release, tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { chromium } from 'playwright-core';

function stats(values) {
  assert.ok(values.length && values.every(Number.isFinite));
  const sorted = [...values].sort((a, b) => a - b);
  const p = (q) => sorted[Math.ceil(q * sorted.length) - 1];
  return { n: values.length, p50: p(0.5), p95: p(0.95), max: p(1) };
}
async function until(check, ms = 30000) {
  const deadline = performance.now() + ms;
  do {
    const value = await check();
    if (value) return value;
    await delay(10);
  } while (performance.now() < deadline);
  throw Error('Timed out waiting for ' + check);
}
const socket = createServer().listen(0, '127.0.0.1');
await once(socket, 'listening');
const port = socket.address().port;
await new Promise((resolve) => socket.close(resolve));
const origin = 'http://127.0.0.1:' + port;
const home = mkdtempSync(join(tmpdir(), 'yy-web-perf-'));
const fixture = resolve('scripts/test-support/web-acp-agent.mjs');
const server = spawn(process.execPath, [resolve('dist/bin/cli.mjs'), 'web', 'serve'], {
  cwd: home,
  stdio: ['ignore', 'ignore', 'inherit'],
  env: {
    HOME: home,
    PATH: process.env.PATH,
    TMUX_TMPDIR: home,
    YYLO_WEB_PORT: String(port),
    YYLO_WEB_HOME: home,
    YYLO_PI_ACP_BIN: fixture,
    YYLO_ANTIGRAVITY_BIN: fixture,
  },
});
const exited = once(server, 'exit');
const rss = () =>
  Number(
    execFileSync('ps', ['-o', 'rss=', '-p', String(server.pid)], { encoding: 'utf8' }).trim(),
  ) / 1024;
let browser,
  cookie = '';
async function api(op, data = {}) {
  const response = await fetch(origin + '/api', {
    method: 'POST',
    headers: { origin, cookie, 'content-type': 'application/json' },
    body: JSON.stringify({ op, ...data }),
    signal: AbortSignal.timeout(25000),
  });
  const result = await response.json();
  assert.ok(response.ok, op + ' ' + result.error);
  cookie = response.headers.get('set-cookie')?.split(';')[0] || cookie;
  return result;
}
const send = (prompt, agent = 'pi', id) => api('send', { transport: 'acp', agent, id, prompt });
const events = (id, data = {}) => api('events', { id, seen: 'no', ...data });
async function complete(id, after = 0, observe = () => {}) {
  const deadline = performance.now() + 30000;
  const rows = [];
  do {
    const p = await events(id, { after, wait: true });
    observe(p.events, Date.now());
    for (const e of p.events) {
      assert.equal(e.seq, ++after);
      assert.notEqual(e.type, 'error', e.text);
      rows.push(e);
    }
    if (!p.busy && !p.more) return rows;
  } while (performance.now() < deadline);
  throw Error('Turn did not finish');
}
try {
  await until(async () => {
    assert.equal(server.exitCode, null);
    return fetch(origin + '/status').then(
      (r) => r.ok,
      () => false,
    );
  });
  const password = readFileSync(join(home, '.env'), 'utf8').match(/^PASSWORD=(.+)$/m)[1];
  await api('login', { password });
  browser = await chromium.launch();
  const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  const errors = [];
  page.on('pageerror', (e) => errors.push(e.message));
  await page.goto(origin);
  await page.fill('#password', password);
  await page.press('#password', 'Enter');
  await page.waitForSelector('#app');
  async function open(id, selector) {
    await page.evaluate((id) => {
      localStorage.last = id;
    }, id);
    await page.reload();
    await page.waitForSelector(selector);
    return page.evaluate(
      () => new Promise((resolve) => requestAnimationFrame(() => resolve(performance.now()))),
    );
  }
  const report = {
    node: process.version,
    os: [platform(), release(), arch()],
    cpu: cpus()[0]?.model,
    chromium: browser.version(),
    rssMiB: { idle: rss() },
    profiles: {},
  };
  for (const agent of ['pi', 'antigravity']) {
    const { id } = await send('warmup', agent);
    const warmup = await complete(id);
    await open(id, '.assistant strong');
    // Agent, browser and server share the host wall clock. Observe the actual rendered Markdown.
    await page.evaluate(() => {
      window.samples = [];
      const observer = new MutationObserver(() => {
        const ticks = document.querySelectorAll('#messages .assistant strong');
        for (const tick of ticks) {
          const match = /^tick(\d+)x(\d+)$/.exec(tick.textContent);
          if (!match || window.samples[+match[1]]) continue;
          const start = +match[2];
          const sample = (window.samples[+match[1]] = { dom: Date.now() - start });
          requestAnimationFrame(() => (sample.frame = Date.now() - start));
        }
      });
      observer.observe(document.querySelector('#messages'), { childList: true, subtree: true });
      window.stopSamples = () => observer.disconnect();
    });
    await send('benchmark-clock', agent, id);
    const transport = [];
    const rows = await complete(id, warmup.at(-1).seq, (events, received) => {
      for (const e of events)
        for (const tick of (e.text || '').matchAll(/tick(\d+)x(\d+)/g))
          if (+tick[1] >= 5) transport.push(received - Number(tick[2]));
    });
    assert.equal(transport.length, 30);
    const ticks = rows
      .map((e) => e.text)
      .join('')
      .match(/tick\d+x\d+/g);
    assert.deepEqual(
      ticks.map((t) => Number(t.slice(4, t.indexOf('x')))),
      Array.from({ length: 35 }, (_, i) => i),
    );
    await page.waitForFunction(() => window.samples[34]?.frame != null);
    const samples = await page.evaluate(() => {
      window.stopSamples();
      return window.samples.slice(5);
    });
    assert.equal(samples.length, 30);
    const domMs = stats(samples.map((x) => x.dom)),
      nextFrameMs = stats(samples.map((x) => x.frame));
    await send('slow', agent, id);
    await page.getByText('Waiting for cancellation').waitFor();
    const reload = [];
    for (let i = 0; i < 6; i++) reload.push(await open(id, '#stop'));
    const reloadMs = stats(reload.slice(1));
    await page.click('#stop');
    await page.waitForSelector('#stop', { state: 'hidden' });
    await api('close', { id });
    report.profiles[agent] = {
      transportMs: stats(transport),
      domMs,
      nextFrameMs,
      reloadMs,
      frameUnder50: nextFrameMs.p95 < 50,
      reloadUnder500: reloadMs.p95 < 500,
    };
    console.error(agent, report.profiles[agent]);
  }
  const start = performance.now();
  const live = await Promise.all(
    Array.from({ length: 20 }, (_, i) => send('slow', i % 2 ? 'pi' : 'antigravity')),
  );
  assert.equal(new Set(live.map((x) => x.id)).size, 20);
  await Promise.all(
    live.map(({ id }) =>
      until(async () => {
        const p = await events(id);
        return p.busy && p.events.some((e) => e.text === 'Waiting for cancellation');
      }),
    ),
  );
  report.twentyBusyMs = performance.now() - start;
  report.rssMiB.twentyBusy = rss();
  await Promise.all(
    live.map(async ({ id }) => {
      await api('stop', { id });
      await until(async () => !(await events(id)).busy);
      await api('close', { id });
    }),
  );
  console.error('20 concurrent turns verified. Writing 5000 two-message turns.');
  let id,
    after = 0;
  const historyStart = performance.now();
  for (let i = 0; i < 5000; i++) {
    const prompt = 'benchmark-history-' + i;
    ({ id } = await send(prompt, 'pi', id));
    const rows = await complete(id, after);
    assert.deepEqual(
      rows.filter((e) => ['user', 'assistant'].includes(e.type)).map((e) => e.text),
      [prompt, 'Answer ' + prompt],
    );
    after = rows.at(-1).seq;
  }
  report.historyWriteMs = performance.now() - historyStart;
  report.historyOpenMs = await open(id, '.assistant');
  await page.getByText('Answer benchmark-history-4999', { exact: true }).waitFor();
  report.mountedRows = await page.locator('#messages [data-seq]').count();
  assert.ok(report.mountedRows > 0 && report.mountedRows <= 120);
  await page.click('#older');
  await page.waitForSelector('#latest');
  await page.click('#latest');
  await page.getByText('Answer benchmark-history-4999', { exact: true }).waitFor();
  const frames = await page.evaluate(async () => {
    const feed = document.querySelector('#feed'),
      range = feed.scrollHeight - feed.clientHeight;
    if (range <= 0) throw Error('No scrollable history');
    const times = [];
    for (let i = 0; i <= 120; i++) {
      feed.scrollTop = (range * (1 - Math.cos((i * Math.PI) / 60))) / 2;
      times.push(await new Promise(requestAnimationFrame));
    }
    // Rejoin the live tail. Scrolling back intentionally pauses incoming rendering.
    feed.scrollTop = feed.scrollHeight;
    await new Promise(requestAnimationFrame);
    return times.slice(1).map((t, i) => t - times[i]);
  });
  report.scrollFrameMs = stats(frames);
  report.scrollFps = (1000 * frames.length) / frames.reduce((a, b) => a + b);
  report.rssMiB.afterHistory = rss();
  await page.evaluate(() => {
    window.gaps = [];
    let last = performance.now();
    function frame(now) {
      window.gaps.push(now - last);
      last = now;
      window.raf = requestAnimationFrame(frame);
    }
    window.raf = requestAnimationFrame(frame);
  });
  const largeStart = performance.now();
  await send('large', 'pi', id);
  const large = await complete(id, after);
  const tool = large.find((e) => e.type === 'tool' && e.truncated);
  assert.ok(tool && JSON.stringify(large).length < 100000);
  await page.locator('.tool summary').filter({ hasText: 'Truncated' }).click();
  await page.getByRole('button', { name: 'Open full data' }).click();
  await page.getByRole('button', { name: 'Next part' }).waitFor();
  report.largePreviewMs = performance.now() - largeStart;
  report.largeFrameMs = stats(
    await page.evaluate(() => {
      cancelAnimationFrame(window.raf);
      return window.gaps.slice(1);
    }),
  );
  let offset = 0,
    bytes = 0;
  do {
    const part = await api('detail', { id, seq: tool.seq, offset });
    assert.ok(part.text.length <= 32768);
    bytes += Buffer.byteLength(part.text);
    offset = part.next;
  } while (offset !== null);
  assert.ok(bytes >= 10 * 1024 * 1024);
  report.detailBytes = bytes;
  await api('close', { id });
  report.rssMiB.afterLarge = rss();
  report.idleUnder100MiB = report.rssMiB.idle < 100;
  assert.deepEqual(errors, []);
  console.log(JSON.stringify(report, (_, v) => (typeof v === 'number' ? +v.toFixed(3) : v), 2));
} finally {
  await browser?.close();
  server.kill('SIGTERM');
  const timer = setTimeout(() => server.kill('SIGKILL'), 5000);
  await exited;
  clearTimeout(timer);
  rmSync(home, { recursive: true, force: true });
}
