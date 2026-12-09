// Exercise real keyboard events and the packaged browser against isolated ACP peers.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { realpathSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { chromium } from 'playwright-core';

const baseline = process.argv.includes('--baseline'),
  screens = process.env.YY_WEB_SCREENSHOTS;
const socket = createServer().listen(0, '127.0.0.1');
await once(socket, 'listening');
const port = socket.address().port;
await new Promise((resolve) => socket.close(resolve));
const home = realpathSync(mkdtempSync(join(tmpdir(), 'yy-web-composer-')));
const fixture = resolve('scripts/test-support/web-acp-agent.mjs');
// A multi-project listener must never bootstrap or absorb the launch project's environment.
const launch = join(home, 'launch');
mkdirSync(join(launch, '.juno_task/scripts'), { recursive: true });
writeFileSync(join(launch, '.juno_task/scripts/bootstrap.sh'), 'exit 61\n');
writeFileSync(join(launch, '.env.yylo'), 'YY_TEST_PROJECT_KEY="fixture only"\n');
const child = spawn(resolve('dist/bin/yylo.sh'), ['--quiet', 'web', 'serve'], {
  cwd: launch,
  stdio: ['ignore', 'ignore', 'inherit'],
  env: {
    HOME: home,
    PATH: process.env.PATH,
    TMUX_TMPDIR: home,
    YYLO_WEB_PORT: String(port),
    YYLO_WEB_HOME: home,
    YYLO_WEB_ACP_IDLE_SECONDS: '2',
    YYLO_PI_ACP_BIN: fixture,
    YYLO_ANTIGRAVITY_BIN: fixture,
  },
});
const exited = once(child, 'exit');
let browser;
try {
  const origin = 'http://127.0.0.1:' + port;
  for (let n = 0; n < 100; n++) {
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
  browser = await chromium.launch();
  const page = await browser.newPage({
    viewport: { width: 469, height: 556 },
    colorScheme: 'light',
  });
  page.setDefaultTimeout(7000);
  const errors = [],
    requests = [];
  page.on('pageerror', (e) => errors.push(e.message));
  page.on('request', (r) => {
    if (r.url() === origin + '/api') requests.push(r.postDataJSON());
  });
  await page.goto(origin);
  await page.fill('#password', readFileSync(join(home, '.env'), 'utf8').trim().slice(9));
  await page.press('#password', 'Enter');
  await page.click('#choose');
  await page.click('#another');
  await page.fill('#name', 'Example project');
  await page.fill('#folder', home);
  await page.locator('#projectForm button.primary').click();
  await page.waitForFunction(
    () => document.querySelector('#projects').selectedOptions[0]?.textContent === 'Example project',
  );
  await page.selectOption('#nativeAgent', 'antigravity');
  await page.click('#start');
  const prompt = page.locator('#prompt');
  const question = 'Summarize the project layout';
  await prompt.fill(question);
  if (baseline) await page.click('#send');
  else {
    assert.equal(requests.filter((r) => r.op === 'prepare').length, 0);
    const models = page.getByRole('button', { name: 'Models', exact: true });
    for (const [label, width, height] of [
      ['desktop', 1280, 800],
      ['narrow', 469, 556],
    ]) {
      await page.setViewportSize({ width, height });
      await models.waitFor();
      const size = await models.evaluate((el) => ({
        width: el.offsetWidth,
        height: el.offsetHeight,
        grow: getComputedStyle(el).flexGrow,
      }));
      assert.ok(size.width <= 100 && size.height <= 38 && size.grow === '0', JSON.stringify(size));
      console.log(label, 'Models', size);
      assert.match(await models.ariaSnapshot(), /Models/);
      assert.match(await models.getAttribute('title'), /Connect/);
      if (screens) await page.screenshot({ path: join(screens, 'yy-models-' + label + '.png') });
    }
    await models.click();
    await page.waitForSelector('#nativeModel:enabled');
    assert.equal(await prompt.inputValue(), question);
    assert.equal(await page.locator('#nativeModel option[value=project]').count(), 0);
    assert.equal(requests.filter((r) => r.op === 'send').length, 0);
    await page.selectOption('#nativeModel', 'b');
    await page.waitForFunction(() =>
      document.querySelector('#status').textContent.includes('Sleeping'),
    );
    await page.reload();
    await page.waitForSelector('#nativeModel:enabled');
    assert.equal(await page.inputValue('#nativeModel'), 'b');
    await prompt.fill(question);
    await prompt.press('Meta+Enter');
  }
  await page.waitForSelector('.markdown pre');
  await page.waitForSelector('#nativeModel:enabled');
  if (!baseline) {
    const sends = requests.filter((r) => r.op === 'send');
    assert.equal(sends.length, 1);
    assert.equal(sends[0].model, 'b');
    assert.ok(sends[0].id);
    assert.equal(await page.locator('.markdown [href^="file:"]').count(), 0);
    await page.locator('.file-ref').first().click();
    assert.match(await page.locator('#filePath').innerText(), /\/commands$/);
    await page.keyboard.press('Escape');
    await prompt.focus();
  }
  for (const [label, width, height] of [
    ['narrow', 469, 556],
    ['desktop', 1280, 800],
  ]) {
    await page.setViewportSize({ width, height });
    await page
      .locator('.assistant small')
      .first()
      .evaluate((n) => {
        const feed = document.querySelector('#feed');
        feed.scrollTop += n.getBoundingClientRect().top - feed.getBoundingClientRect().top - 14;
      });
    await page.waitForTimeout(300);
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
    if (screens)
      await page.screenshot({
        path: join(screens, 'yy-web-' + label + '-' + (baseline ? 'before' : 'after') + '.png'),
      });
  }
  if (!baseline) {
    await page.setViewportSize({ width: 469, height: 556 });
    await prompt.fill('line');
    await prompt.press('Enter');
    await prompt.press('Shift+Enter');
    await prompt.press('Meta+Shift+Enter');
    assert.equal(await prompt.inputValue(), 'line\n\n\n');
    for (const extra of [{ isComposing: true }, { repeat: true }, { keyCode: 229 }]) {
      await prompt.dispatchEvent('keydown', { key: 'Enter', metaKey: true, ...extra });
    }
    assert.equal(requests.filter((r) => r.op === 'send').length, 1);
    await prompt.fill('control shortcut');
    await prompt.press('Control+Enter');
    await page.locator('.user').filter({ hasText: 'control shortcut' }).waitFor();
    await page.waitForSelector('#nativeModel:enabled');
    await page.setViewportSize({ width: 1280, height: 800 });
    await prompt.fill('desktop shortcut');
    await prompt.press('Enter');
    await page.locator('.user').filter({ hasText: 'desktop shortcut' }).waitFor();
    assert.equal(requests.filter((r) => r.op === 'send').length, 3);
    await page.waitForFunction(() =>
      document.querySelector('#status').textContent.includes('Sleeping'),
    );
    assert.equal(await page.locator('#nativeModel').inputValue(), 'b');
    if (!(await page.locator('#side').isVisible())) await page.click('#browse');
    const time = page.locator('nav time').first();
    assert.match(await time.innerText(), /ago|just now/);
    assert.ok(await time.getAttribute('title'));
    const quick = (name) => page.locator('.quick[title*="' + name + '"]');
    await quick('Example project').click();
    assert.equal(await page.locator('#setup').isVisible(), false);
    assert.match(await page.locator('#target').innerText(), /Antigravity/);
    await prompt.fill('isolated draft');
    const saved = page.waitForResponse(
      (r) =>
        r.url().endsWith('/api') &&
        r.request().postDataJSON().op === 'choose' &&
        r.request().postDataJSON().folder === launch,
    );
    await quick('launch').click();
    assert.ok((await saved).ok());
    assert.equal(await prompt.inputValue(), '');
    assert.match(await page.locator('#target').innerText(), /Pi/);
    await quick('Example project').click();
    assert.equal(await prompt.inputValue(), 'isolated draft');
    const selected = page.waitForResponse(
      (r) =>
        r.url().endsWith('/api') &&
        r.request().postDataJSON().op === 'choose' &&
        r.request().postDataJSON().folder === launch,
    );
    await quick('launch').click();
    await selected;
    await page.reload();
    await page.locator('.quick').first().waitFor();
    assert.match(await page.locator('.quick').first().getAttribute('title'), /launch/);
    await page.click('#newChat');
    await page.selectOption('#mode', 'advanced');
    await page.click('#start');
    await quick('Example project').click();
    await quick('launch').click();
    assert.match(await page.locator('#target').innerText(), /Shell/);
    assert.match(await page.locator('#status').innerText(), /Full shell/);
    assert.equal(requests.filter((r) => r.op === 'send').length, 3);
  }
  assert.deepEqual(errors, []);
  console.log('Browser checks passed', baseline ? '(baseline)' : '');
} finally {
  await browser?.close();
  if (child.exitCode === null) child.kill();
  await exited;
  rmSync(home, { recursive: true, force: true });
}
