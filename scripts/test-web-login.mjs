// Run after npm run build. Only synthetic credentials enter headless Chromium's clipboard.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { resolve, join } from 'node:path';
import { chromium } from 'playwright-core';

const token = 'abcdef01'.repeat(8);
const browser = await chromium.launch();
async function check(password) {
  const home = mkdtempSync(join(tmpdir(), 'yy-login-'));
  const socket = createServer().listen(0, '127.0.0.1');
  await once(socket, 'listening');
  const port = socket.address().port;
  await new Promise((resolve) => socket.close(resolve));
  const origin = 'http://127.0.0.1:' + port;
  writeFileSync(join(home, '.env'), 'PASSWORD=' + password + '\n', { mode: 0o600 });
  const child = spawn(process.execPath, [resolve('dist/bin/cli.mjs'), 'web', 'serve'], {
    cwd: home,
    env: {
      HOME: home,
      PATH: process.env.PATH,
      TMUX_TMPDIR: home,
      YYLO_WEB_HOME: home,
      YYLO_WEB_PORT: String(port),
    },
    stdio: 'ignore',
  });
  const exited = once(child, 'exit');
  const context = await browser.newContext({
    permissions: ['clipboard-read', 'clipboard-write'],
    viewport: { width: 360, height: 560 },
  });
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
    const page = await context.newPage();
    page.setDefaultTimeout(5000);
    const errors = [];
    page.on('pageerror', (e) => errors.push(e.message));
    await Promise.all([
      page.waitForResponse((r) => r.url() === origin + '/api'),
      page.goto(origin),
    ]);
    const field = page.locator('#password'),
      submit = page.locator('#signIn'),
      error = page.locator('#authError');
    assert.equal(await page.locator('#passwordHint').count(), 0);
    assert.equal(await field.getAttribute('aria-describedby'), null);
    assert.doesNotMatch(await page.locator('#login').innerText(), /yy web status|PASSWORD=/);
    await page.evaluate(() =>
      document.addEventListener('paste', (e) => {
        if (e.isTrusted) window.pasted = true;
      }),
    );
    async function paste(text, expected) {
      await field.selectText();
      await field.focus();
      await field.evaluate((el) => el.select());
      await page.evaluate(async (value) => {
        window.pasted = false;
        await navigator.clipboard.writeText(value);
      }, text);
      await page.keyboard.press('ControlOrMeta+v');
      assert.ok(await page.evaluate(() => window.pasted), 'Expected a trusted clipboard paste');
      assert.equal(await field.inputValue(), expected);
    }
    if (password === token) {
      for (const text of [token + '\n', '  ' + token + '  ', ' \tPASSWORD=' + token + '\r\n'])
        await paste(text, token);
      for (const text of [
        'PASSWORD=' + token.slice(1),
        'OTHER=' + token,
        'PASSWORD=' + token + 'x',
        '  ordinary password  ',
        'prefix PASSWORD=' + token,
      ])
        await paste(text, text);
      await paste('PASSWORD=' + 'f'.repeat(64), 'f'.repeat(64));
      await page.getByRole('button', { name: 'Show password' }).click();
      assert.equal(await field.getAttribute('type'), 'text');
      await page.getByRole('button', { name: 'Hide password' }).click();
      assert.equal(await field.getAttribute('type'), 'password');
      await submit.click();
      await error.getByText(/Incorrect password/).waitFor();
      let release;
      const gate = new Promise((resolve) => {
        release = resolve;
      });
      let attempts = 0;
      await page.route('**/api', async (route) => {
        attempts++;
        await gate;
        await route.fulfill({ status: 403, body: 'Forbidden' });
      });
      await submit.click();
      assert.equal(await error.innerText(), '');
      assert.ok(await submit.isDisabled());
      await page.locator('#login').evaluate((form) => form.requestSubmit());
      release();
      await error.getByText(/Access denied/).waitFor();
      assert.equal(attempts, 1);
      await page.unroute('**/api');
      await page.route('**/api', (route) => route.abort(), { times: 1 });
      await submit.click();
      await error.getByText(/Cannot reach/).waitFor();
      await paste(' PASSWORD=' + token + '\n', token);
      assert.equal(await error.innerText(), '');
    } else {
      await paste(' ' + password + ' ', ' ' + password + ' ');
      await submit.click();
      await error.getByText(/Incorrect password/).waitFor();
      await paste(password, password);
    }
    await field.press('Enter');
    await page.locator('#app').waitFor();
    assert.equal(await field.inputValue(), '');
    assert.deepEqual(errors, []);
  } finally {
    await context.close();
    if (child.exitCode === null) child.kill();
    await exited;
    rmSync(home, { recursive: true, force: true });
  }
}
try {
  await check(token);
  await check('PASSWORD=' + token);
  await check('ordinary custom = password');
  console.log('Clipboard paste, exact custom passwords, login errors and retries passed');
} finally {
  await browser.close();
}
