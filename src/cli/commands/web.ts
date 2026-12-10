import { resolveContinueScopeContext } from '../../core/continue-scope.js';
import { getSessionContinuityFilePath } from '../../core/session-continuity-state.js';
import { Store, type Chat, type Turn } from './web-store.js';
import * as fs from 'node:fs';
import * as path from 'node:path';
import { fileURLToPath } from 'node:url';
import { homedir } from 'node:os';
import { randomBytes, randomUUID, timingSafeEqual, createHash } from 'node:crypto';
import { createServer } from 'node:http';
import { execFileSync, spawn } from 'node:child_process';
import { readVoice, playVoice } from './web-voice-http.js';
import { NativeChats } from './web-acp.js';
import { page } from './web-page.js';

const home = path.resolve(process.env.YYLO_WEB_HOME || path.join(homedir(), '.yylo', 'web')),
  env = path.join(home, '.env');
const port = Number(process.env.YYLO_WEB_PORT || 4876),
  host = '127.0.0.1',
  url = 'http://' + host + ':' + port;
const key = () => randomBytes(32).toString('hex');
const hash = (s: string) => createHash('sha256').update(s).digest();
const agents = ['pi', 'claude', 'codex', 'gemini', 'cursor'];
const tm = (...args: string[]) =>
  execFileSync('tmux', ['-L', 'yylo-web', ...args], {
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'pipe'],
    maxBuffer: 4000000,
    timeout: 4000,
  });
let store: Store;
let native: NativeChats;
// Resolve only the exact web scope. Never attribute usage by folder or timing.
const inspected = new Set<string>();
function usage(c: Chat) {
  try {
    const file = getSessionContinuityFilePath(c.folder);
    if (!fs.existsSync(file)) return;
    const { scopeHash } = resolveContinueScopeContext(
      { YYLO_CONTINUE_SCOPE: 'web-' + c.id },
      process.ppid,
      c.folder,
    );
    const scope = JSON.parse(fs.readFileSync(file, 'utf8')).scopes[scopeHash];
    if (!scope) return;
    if (scope.settings?.model) c.model = scope.settings.model;
    if (c.agent === 'pi') {
      const id = 'pi-' + scope.branches[scope.active].session_id;
      const row = piFiles().find((x) => x.id === id);
      if (row) store.importPi(row);
      const native = store.get(id);
      if (native?.model) c.model = native.model;
      if (native?.cost != null) c.cost = native.cost;
      const last = native?.turns?.at(-1);
      const question = native?.turns
        ?.slice()
        .reverse()
        .find((t) => t.role === 'user');
      if (last?.role === 'assistant' && question?.text === c.turns?.at(-1)?.text)
        c.answer = last.text;
    }
    store.metadata(c);
  } catch (e) {
    console.warn('Session metadata unavailable', String(e));
  }
}
function capture(c: Chat) {
  const state = live(c);
  if (state && state.output !== c.snapshot) {
    c.snapshot = state.output;
    store.save(c);
  }
  if (state && !state.busy && c.agent !== 'shell' && !inspected.has(c.id)) {
    inspected.add(c.id);
    usage(c);
  }
  return state;
}
function refresh() {
  let ids: string[] = [];
  try {
    ids = tm('list-sessions', '-F', '#{session_name}').trim().split('\n');
  } catch {
    return;
  }
  for (const id of ids) {
    const c = store.get(id);
    if (c?.pane) capture(c);
  }
}
function indexPi() {
  for (const row of piFiles()) {
    try {
      store.importPi(row);
    } catch (e) {
      console.warn('Pi import failed', String(e));
    }
  }
}
function turns(c: Chat): Turn[] {
  return [
    ...(c.turns ?? (c.history ? [{ role: 'history', text: c.history }] : [])),
    ...(c.snapshot
      ? [{ role: c.agent === 'shell' ? 'terminal' : 'assistant', text: c.answer || c.snapshot }]
      : []),
  ];
}
function live(c: Chat) {
  try {
    const [id, dead] = tm('display-message', '-p', '-t', c.pane, '#{session_name} #{pane_dead}')
      .trim()
      .split(' ');
    if (id !== c.id) return null;
    return {
      busy: dead === '0',
      output: tm('capture-pane', '-p', '-J', '-S', '-5000', '-t', c.pane).trimEnd(),
    };
  } catch {
    return null;
  }
}
export function agentArgs(agent: string, prompt: string, resume?: string, fork = false) {
  if (!agents.includes(agent) || !prompt.trim() || prompt.includes('\0'))
    throw Error('Choose an agent and enter a message');
  if (fork && (!resume || agent !== 'pi')) throw Error('Native fork requires a Pi session');
  return [
    agent,
    ...(resume ? ['--resume', resume] : []),
    ...(fork ? ['--clone', prompt] : ['--', prompt]),
  ];
}
function piFiles() {
  const root = path.join(
    process.env.PI_CODING_AGENT_DIR || path.join(homedir(), '.pi', 'agent'),
    'sessions',
  );
  const rows: { id: string; title: string; folder: string; agent: string; source: string }[] = [];
  if (!fs.existsSync(root)) return rows;
  for (const dir of fs.readdirSync(root, { withFileTypes: true }).filter((d) => d.isDirectory())) {
    for (const name of fs
      .readdirSync(path.join(root, dir.name))
      .filter((n) => n.endsWith('.jsonl'))) {
      const source = path.join(root, dir.name, name);
      try {
        const fd = fs.openSync(source, 'r'),
          buf = Buffer.alloc(8192);
        try {
          fs.readSync(fd, buf);
        } finally {
          fs.closeSync(fd);
        }
        const lines = buf.toString().split('\n');
        const h = JSON.parse(lines[0]!);
        let title = '';
        for (const line of lines.slice(1)) {
          try {
            const m = JSON.parse(line).message;
            if (m?.role === 'user') {
              title = String(
                typeof m.content === 'string'
                  ? m.content
                  : m.content.find((part: { text?: string }) => part.text)?.text || '',
              ).slice(0, 80);
              break;
            }
          } catch {
            continue;
          }
        }
        if (h.type === 'session' && typeof h.cwd === 'string' && typeof h.id === 'string')
          rows.push({
            id: 'pi-' + h.id,
            title: title || 'Pi · ' + name.slice(0, 19) + ' · ' + h.id.slice(0, 8),
            folder: h.cwd,
            agent: 'pi',
            source,
          });
      } catch {
        continue;
      }
    }
  }
  return rows;
}
function dispatch(b: Record<string, string>, signal: AbortSignal) {
  if (b.op === 'choose') {
    const { folder, agent, transport } = b;
    const valid =
      transport === 'acp'
        ? ['pi', 'antigravity']
        : transport === 'legacy'
          ? ['pi', 'claude', 'codex', 'gemini', 'cursor', 'shell']
          : [];
    if (
      !folder ||
      !agent ||
      !transport ||
      !valid.includes(agent) ||
      (folder !== process.cwd() &&
        !store.db.prepare('SELECT 1 FROM projects WHERE folder=?').get(folder))
    )
      throw Error('Unknown project or agent');
    store.project(folder, path.basename(folder) || folder, false);
    store.choose(folder, agent, transport);
    return {};
  }
  if (b.op === 'project') {
    const folder = fs.realpathSync(b.folder || '');
    if (!fs.statSync(folder).isDirectory() || !b.name?.trim())
      throw Error('Enter a project name and an existing folder');
    store.project(folder, b.name.trim());
    return { folder };
  }
  if (b.op === 'list') {
    if (b.scan !== 'no') indexPi();
    return { folder: process.cwd(), ...store.list(b.q || '') };
  }
  const record = b.id ? store.get(b.id) : undefined;
  if (b.id && !record) throw Error('Unknown session');
  if (record?.transport === 'acp' || b.transport === 'acp') {
    if (b.op === 'unread' && record) {
      store.seen(record.id, false);
      return {};
    }
    return native.dispatch(b, record, signal);
  }
  const old = record?.source ? record : undefined,
    c = old ? undefined : record;
  const state = c && capture(c);
  const history = record ? record.history + (record.snapshot || '') : '';
  if (b.op === 'unread' && record) {
    store.seen(record.id, false);
    return {};
  }
  if (b.op === 'read' && record) {
    if (b.seen !== 'no') store.seen(record.id, true);
    const status = { version: record.version, busy: !!state?.busy, offline: !!c && !state };
    if (b.version && b.version === record.version) return status;
    return { ...status, history, turns: turns(record) };
  }
  if (b.op === 'stop' && c && state?.busy) {
    tm('send-keys', '-t', c.pane, 'C-c');
    return {};
  }
  if (b.op !== 'send') throw Error('Unknown action');
  const prompt = b.prompt || '',
    fork = b.fork === 'yes',
    shell = b.mode === 'advanced';
  if (!prompt.trim() || prompt.length > 32000) throw Error('Enter up to 32000 characters');
  if (c && !fork && shell !== (c.agent === 'shell'))
    throw Error('Start a separate session to change modes');
  if (shell && (old || fork)) throw Error('Open a new Advanced session');
  const folder = fs.realpathSync(c?.folder || old?.folder || b.folder || process.cwd());
  if (!fs.statSync(folder).isDirectory()) throw Error('Choose a directory');
  const agent = shell
    ? 'shell'
    : old?.agent || (c?.agent !== 'shell' ? c?.agent : undefined) || b.agent || 'pi';
  if (c && !fork && !state) throw Error('Window unavailable. Copy context to continue.');
  if (c && !fork && state?.busy && !shell) throw Error('Wait for the agent or interrupt it first');
  const fresh = !c || fork;
  const chat: Chat = fresh
    ? {
        id: randomUUID(),
        title: prompt.slice(0, 65),
        folder,
        agent,
        pane: '',
        history: fork || old ? history + '\n\n' : '',
      }
    : c;
  const message =
    fork && c
      ? 'Prior transcript for context:\n' + history.slice(-24000) + '\n\nNew request:\n' + prompt
      : prompt;
  const args = shell
    ? []
    : fresh
      ? agentArgs(agent, message, old?.id.slice(3), fork && !!old)
      : ['cc', '--', prompt];
  if (fresh) {
    chat.pane = tm(
      'new-session',
      '-d',
      '-P',
      '-F',
      '#{pane_id}',
      '-s',
      chat.id,
      '-n',
      agent,
      '-c',
      folder,
      '-x',
      '110',
      '-y',
      '32',
      shell ? process.env.SHELL || '/bin/sh' : '/bin/sleep',
      ...(shell ? [] : ['600']),
    ).trim();
    tm('set-option', '-w', '-t', chat.pane, 'remain-on-exit', 'on');
  }
  if (shell) {
    if (!fresh && !state?.busy) throw Error('Shell exited');
    const buffer = 'web-' + chat.id;
    execFileSync('tmux', ['-L', 'yylo-web', 'load-buffer', '-b', buffer, '-'], { input: prompt });
    tm('paste-buffer', '-d', '-p', '-b', buffer, '-t', chat.pane);
    tm('send-keys', '-t', chat.pane, 'Enter');
  } else {
    chat.turns = [...(record ? turns(record) : []), { role: 'user', text: prompt }];
    delete chat.snapshot;
    delete chat.answer;
    chat.history = (fresh ? chat.history : history + '\n\n') + 'You\n' + prompt + '\n\n';
    tm(
      'respawn-pane',
      ...(fresh ? ['-k'] : []),
      '-t',
      chat.pane,
      '-c',
      folder,
      '/usr/bin/env',
      'YYLO_CONTINUE_SCOPE=web-' + chat.id,
      process.execPath,
      process.argv[1]!,
      ...args,
    );
  }
  inspected.delete(chat.id);
  store.save(chat);
  return { id: chat.id };
}
// The published CLI ships the standalone browser bundle alongside its entry point.
// Source-mode development builds the same entry once, without runtime CDN access.
async function browserAsset() {
  const dir =
    typeof __dirname === 'string' ? __dirname : path.dirname(fileURLToPath(import.meta.url));
  if (path.basename(dir) !== 'commands') return fs.readFileSync(path.join(dir, 'web-native.js'));
  const { build } = await import('esbuild');
  const result = await build({
    entryPoints: [path.join(dir, 'web-native.ts')],
    bundle: true,
    globalName: 'YYNative',
    target: 'es2022',
    write: false,
  });
  return result.outputFiles[0]!.contents;
}

export async function web(action: string) {
  if (!Number.isInteger(port) || port < 1 || port > 65535) throw Error('Invalid port');
  fs.mkdirSync(home, { recursive: true, mode: 0o700 });
  if (!fs.existsSync(env))
    fs.writeFileSync(env, 'PASSWORD=' + key() + '\n', { flag: 'wx', mode: 0o600 });
  const password = fs
    .readFileSync(env, 'utf8')
    .match(/^PASSWORD=(.+)$/m)?.[1]
    ?.trim();
  if (!password || password.length < 16) throw Error('Set PASSWORD (16+ characters) in ' + env);
  const control = path.join(home, port + '.control');
  const status = async () => {
    try {
      return (
        (await (await fetch(url + '/status', { signal: AbortSignal.timeout(800) })).text()) ===
        'YYLO web'
      );
    } catch {
      return false;
    }
  };
  if (action === 'status') {
    console.log((await status()) ? url + ' · ' + env : 'Stopped');
    return;
  }
  if (action === 'disable') {
    if (await status()) {
      const r = await fetch(url + '/disable', {
        method: 'POST',
        headers: { 'x-control': fs.readFileSync(control, 'utf8') },
        redirect: 'error',
      });
      if (!r.ok) throw Error('Stop failed');
    }
    console.log('Stopped');
    return;
  }
  if (action === 'enable') {
    if (!(await status())) {
      const log = fs.openSync(path.join(home, 'server.log'), 'a', 0o600);
      const child = spawn(process.execPath, [process.argv[1]!, 'web', 'serve'], {
        detached: true,
        stdio: ['ignore', log, log],
      });
      fs.closeSync(log);
      child.unref();
      for (let i = 0; i < 50 && !(await status()); i++)
        await new Promise((r) => setTimeout(r, 100));
      if (!(await status())) throw Error('See ' + home + '/server.log');
    }
    console.log(url + ' · Password in ' + env);
    return;
  }
  if (action !== 'serve') throw Error('Use enable, disable, status or serve');
  const browser = await browserAsset();
  // Only the shipped shell may run inline. Never grant executable markup to chat content.
  // Only normalize clipboard input for generated-format credentials. A custom
  // password can itself be a literal PASSWORD= line. Keep the script hash stable.
  const loginPage = /^[a-f0-9]{64}$/i.test(password) ? page : page.replace('data-token-paste', '');
  const scriptHash = hash(page.split('<script>')[1]!.split('</script>')[0]!).toString('base64');
  const secret = key(),
    sessions = new Map<string, number>();
  let uploads = 0;
  const server = createServer(async (req, res) => {
    res.setHeader('Cache-Control', 'no-store');
    res.setHeader(
      'Content-Security-Policy',
      `default-src 'self'; media-src 'self' blob:; script-src 'self' 'sha256-${scriptHash}'; style-src 'unsafe-inline'; object-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'`,
    );
    const deny = (error?: 'invalid_password' | 'sign_in_required') => {
      res.writeHead(error === 'invalid_password' ? 401 : 403);
      res.end(error ? JSON.stringify({ error }) : undefined);
    };
    const authority = req.headers.host;
    if (![host + ':' + port, 'localhost:' + port].includes(authority || '')) return deny();
    if (req.url === '/status') {
      res.end('YYLO web');
      return;
    }
    if (req.url === '/disable' && req.method === 'POST' && req.headers['x-control'] === secret) {
      res.end();
      sessions.clear();
      native.close();
      server.close();
      return;
    }
    if (req.url === '/') {
      res.setHeader('Content-Type', 'text/html; charset=utf-8');
      res.end(loginPage);
      return;
    }
    if (req.url === '/native.js') {
      res.setHeader('Content-Type', 'text/javascript; charset=utf-8');
      res.end(browser);
      return;
    }
    if (req.url === '/manifest.webmanifest') {
      res.setHeader('Content-Type', 'application/manifest+json');
      res.end(
        JSON.stringify({
          name: 'YYLO',
          start_url: '/',
          display: 'standalone',
          theme_color: '#17493c',
        }),
      );
      return;
    }
    const token = req.headers.cookie?.match(/(?:^|; *)yyweb=([a-f0-9]+)/)?.[1] || '';
    const signedIn = () => (sessions.get(token) || 0) >= Date.now();
    if (req.url?.startsWith('/voice?') && req.method === 'GET') {
      if (
        !signedIn() ||
        req.headers['sec-fetch-site'] !== 'same-origin' ||
        (req.headers.origin && req.headers.origin !== 'http://' + authority)
      )
        return deny();
      const q = new URL(req.url, 'http://' + authority).searchParams;
      const clip = native.journal.voice(q.get('id') || '', Number(q.get('seq')));
      if (!clip) {
        res.writeHead(404);
        res.end();
        return;
      }
      return playVoice(res, clip, req.headers.range);
    }
    if (req.url === '/voice' && req.method === 'POST') {
      res.setHeader('Content-Type', 'application/json');
      if (
        req.headers.origin !== 'http://' + authority ||
        !req.headers['content-type']?.startsWith('multipart/form-data;')
      )
        return deny();
      if (!signedIn()) return deny('sign_in_required');
      if (uploads >= 8) {
        res.writeHead(429);
        res.end(JSON.stringify({ error: 'Too many voice uploads. Try again.' }));
        return;
      }
      uploads++;
      const abort = new AbortController();
      res.once('close', () => abort.abort());
      try {
        const { message: b, voice } = await readVoice(req);
        if (!signedIn()) return deny('sign_in_required');
        if (
          b?.op !== 'send' ||
          b.transport !== 'acp' ||
          b.agent !== 'antigravity' ||
          typeof b.folder !== 'string' ||
          (b.id && typeof b.id !== 'string')
        )
          throw Error('Voice requires native Antigravity');
        const record = b.id ? store.get(b.id) : undefined;
        if (b.id && !record) throw Error('Unknown session');
        const result = await native.dispatch(b, record, abort.signal, voice);
        if (!signedIn()) return deny('sign_in_required');
        res.end(JSON.stringify(result));
      } catch (e) {
        req.resume();
        res.statusCode = 400;
        res.end(JSON.stringify({ error: String(e).slice(0, 400) }));
      } finally {
        uploads--;
      }
      return;
    }
    if (
      req.url !== '/api' ||
      req.method !== 'POST' ||
      req.headers.origin !== 'http://' + authority ||
      req.headers['content-type'] !== 'application/json'
    )
      return deny();
    res.setHeader('Content-Type', 'application/json');
    try {
      const raw = await new Promise<string>((resolve, reject) => {
        let body = '';
        req.setEncoding('utf8');
        req.on('data', (chunk: string) => {
          if (body.length <= 150000) body += chunk;
          if (body.length > 150000) reject(Error('Request too large'));
        });
        req.on('end', () => resolve(body));
        req.on('error', reject);
      });
      const b = JSON.parse(raw);
      if (b.op === 'login') {
        if (!timingSafeEqual(hash(String(b.password)), hash(password)))
          return deny('invalid_password');
        const id = key();
        sessions.set(id, Date.now() + 86400000);
        res.setHeader(
          'Set-Cookie',
          'yyweb=' + id + '; HttpOnly; SameSite=Strict; Path=/; Max-Age=86400',
        );
        res.end('{}');
        return;
      }
      if (!signedIn()) return deny('sign_in_required');
      if (b.op === 'logout') {
        sessions.delete(token);
        res.end('{}');
        return;
      }
      const abort = new AbortController();
      res.once('close', () => abort.abort());
      const result = await dispatch(b, abort.signal);
      if (!signedIn()) return deny('sign_in_required');
      res.end(JSON.stringify(result));
    } catch (e) {
      res.statusCode = 400;
      res.end(JSON.stringify({ error: String(e).slice(0, 400) }));
    }
  });
  store = new Store(home, true);
  server.once('close', () => store.releaseOwner());
  server.listen(port, host, () => {
    native = new NativeChats(store);
    const shutdown = () => {
      sessions.clear();
      native.close();
      server.close();
    };
    process.once('SIGTERM', shutdown);
    process.once('SIGINT', shutdown);
    refresh();
    setInterval(refresh, 3000).unref();
    fs.writeFileSync(control, secret, { mode: 0o600 });
    console.log(url);
  });
}
