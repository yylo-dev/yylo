// Run after npm run build. Chromium always uses its synthetic microphone.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { resolve, join } from 'node:path';
import { chromium } from 'playwright-core';

const home = mkdtempSync(join(tmpdir(), 'yy-voice-'));
const socket = createServer().listen(0, '127.0.0.1');
await once(socket, 'listening');
const port = socket.address().port;
await new Promise((resolve) => socket.close(resolve));
const origin = 'http://127.0.0.1:' + port;
const child = spawn(process.execPath, [resolve('dist/bin/cli.mjs'), 'web', 'serve'], {
  cwd: home,
  env: {
    HOME: home,
    PATH: process.env.PATH,
    TMUX_TMPDIR: home,
    YYLO_WEB_PORT: String(port),
    YYLO_WEB_HOME: home,
    YYLO_WEB_ACP_IDLE_SECONDS: '0',
    YYLO_ANTIGRAVITY_BIN: resolve('scripts/test-support/web-acp-agent.mjs'),
  },
  stdio: 'ignore',
});
const exited = once(child, 'exit');
let browser;
try {
  for (let n = 0; n < 150; n++) {
    if (
      await fetch(origin + '/status').then(
        (r) => r.ok,
        () => false,
      )
    )
      break;
    assert.equal(child.exitCode, null);
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  browser = await chromium.launch({
    args: ['--use-fake-device-for-media-stream', '--use-fake-ui-for-media-stream'],
  });
  const page = await browser.newPage({
    viewport: { width: 375, height: 660 },
    permissions: ['microphone'],
  });
  page.setDefaultTimeout(8000);
  const errors = [];
  let uploads = 0;
  page.on('pageerror', (e) => errors.push(e.message));
  page.on('request', (r) => {
    if (r.url() === origin + '/voice') uploads++;
  });
  await page.addInitScript(() => {
    window.tracks = [];
    const get = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices);
    navigator.mediaDevices.getUserMedia = async (constraints) => {
      if (window.deny) throw new DOMException('Denied', 'NotAllowedError');
      const stream = await get(constraints);
      window.tracks.push(...stream.getTracks());
      if (window.delay) await new Promise((resolve) => (window.release = resolve));
      return stream;
    };
  });
  await page.goto(origin);
  await page.fill('#password', readFileSync(join(home, '.env'), 'utf8').trim().slice(9));
  await page.press('#password', 'Enter');
  await page.waitForSelector('#app');
  const mic = page.locator('#mic'),
    preview = page.locator('#preview');
  assert.ok(await mic.isHidden());
  async function draft() {
    await page.click('#target');
    await page.selectOption('#mode', 'acp');
    await page.selectOption('#nativeAgent', 'antigravity');
    await page.click('#start');
    await mic.waitFor();
  }
  async function record() {
    await mic.click();
    await page.getByRole('button', { name: 'Stop recording' }).waitFor();
    assert.ok(await page.locator('#send').isDisabled());
    await page.waitForTimeout(850);
  }
  const stopped = () =>
    page.waitForFunction(() => window.tracks.every((t) => t.readyState === 'ended'));
  await draft();
  assert.equal(await page.evaluate(() => window.tracks.length), 0);
  await page.evaluate(() => (window.deny = true));
  await mic.click();
  await page.getByText(/Microphone access denied/).waitFor();
  await page.evaluate(() => {
    window.deny = false;
    window.delay = true;
  });
  await mic.click();
  await page.waitForFunction(() => !!window.release);
  await draft();
  await page.evaluate(() => {
    window.delay = false;
    window.release();
  });
  await stopped();
  await record();
  await draft();
  await stopped();
  await record();
  await mic.click();
  await preview.waitFor();
  await stopped();
  await preview.evaluate((a) => a.play());
  await page.click('#discard');
  assert.ok(await preview.isHidden());
  assert.equal(uploads, 0);
  await record();
  await mic.click();
  await preview.waitFor();
  assert.equal(uploads, 0);
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  await page.route(
    '**/voice',
    (r) => r.fulfill({ status: 400, json: { error: 'This connection does not advertise audio' } }),
    { times: 1 },
  );
  await page.click('#send');
  await page.getByText(/does not advertise audio/).waitFor();
  assert.ok(await preview.isVisible());
  await page.click('#send');
  await page.getByText(/Received audio\/webm .*voice only/).waitFor();
  await page.waitForFunction(() =>
    document.querySelector('#status').textContent.includes('Sleeping'),
  );
  await page.reload();
  const player = page.locator('.native.voice audio').first();
  await player.waitFor();
  await player.evaluate((a) => a.play());
  const url = new URL(await player.getAttribute('src'), origin).href;
  assert.equal((await fetch(url)).status, 403);
  const bytes = await page.evaluate(async (url) => {
    const part = await fetch(url, { headers: { Range: 'bytes=0-3' } });
    return [part.status, ...new Uint8Array(await part.arrayBuffer())];
  }, url);
  assert.deepEqual(bytes, [206, 26, 69, 223, 163]);
  const invalid = await page.evaluate(async () => {
    const statuses = [];
    for (const [type, size] of [
      ['audio/webm', 5],
      ['text/plain', 99],
      ['audio/mp4', 2200000],
      ['audio/webm', 3000000],
    ]) {
      const form = new FormData();
      form.append('message', '{}');
      form.append('seconds', '1');
      form.append('audio', new Blob([new Uint8Array(size)], { type }));
      const response = await fetch('/voice', { method: 'POST', body: form });
      statuses.push([response.status, (await response.json()).error]);
    }
    return statuses;
  });
  assert.deepEqual(
    invalid.map(([code]) => code),
    [400, 400, 400, 400],
  );
  assert.match(invalid[0][1], /WebM/);
  assert.match(invalid[1][1], /WebM/);
  assert.match(invalid[2][1], /2 MiB/);
  assert.match(invalid[3][1], /too large/);
  await page.setViewportSize({ width: 1280, height: 800 });
  await record();
  await mic.click();
  await preview.waitFor();
  await page.fill('#prompt', 'second caption');
  await page.click('#send');
  await page.getByText(/Received audio\/webm .*second caption/).waitFor();
  assert.equal(await page.locator('.native.voice audio').count(), 2);
  await page.waitForFunction(() =>
    document.querySelector('#status').textContent.includes('Sleeping'),
  );
  await record();
  await page.route('**/api', (route) =>
    route.request().postDataJSON().op === 'logout' ? route.abort() : route.continue(),
  );
  assert.ok(await page.evaluate(() => window.tracks.some((t) => t.readyState === 'live')));
  await page.click('#logout');
  await stopped();
  assert.deepEqual(errors, []);
  console.log(
    'Synthetic microphone, permission and navigation cleanup, preview, discard, retry, audio-only, caption, sleep, reload, authenticated range playback and upload limits passed.',
  );
} finally {
  await browser?.close();
  if (child.exitCode === null) child.kill();
  await exited;
  rmSync(home, { recursive: true, force: true });
}
