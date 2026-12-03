import * as fs from 'node:fs';
import * as path from 'node:path';
import { homedir } from 'node:os';
import { randomBytes, randomUUID, timingSafeEqual, createHash } from 'node:crypto';
import { createServer } from 'node:http';
import { execFileSync, spawn } from 'node:child_process';
import { page } from './web-page.js';

const home = path.join(homedir(), '.yylo', 'web'),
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
type Chat = {
  id: string;
  title: string;
  folder: string;
  agent: string;
  pane: string;
  history: string;
  snapshot?: string;
};
const file = (id: string) => path.join(home, id + '.json');
function chats(): Chat[] {
  return fs
    .readdirSync(home)
    .filter((n) => /^[a-f0-9-]{36}\.json$/.test(n))
    .map((n) => JSON.parse(fs.readFileSync(path.join(home, n), 'utf8')));
}
function save(c: Chat) {
  fs.writeFileSync(file(c.id) + '.tmp', JSON.stringify(c), { mode: 0o600 });
  fs.renameSync(file(c.id) + '.tmp', file(c.id));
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
function transcript(source: string) {
  return fs
    .readFileSync(source, 'utf8')
    .split('\n')
    .map((line) => {
      try {
        const m = JSON.parse(line).message;
        if (!['user', 'assistant'].includes(m?.role)) return '';
        return (
          m.role +
          '\n' +
          (typeof m.content === 'string'
            ? m.content
            : m.content.map((v: { text?: string }) => v.text || '').join('\n'))
        );
      } catch {
        return '';
      }
    })
    .filter(Boolean)
    .join('\n\n');
}
let nativeIndex: ReturnType<typeof piFiles> | undefined;
function dispatch(b: Record<string, string>) {
  const c = chats().find((x) => x.id === b.id);
  if (b.op === 'list') nativeIndex = piFiles();
  const old = b.id?.startsWith('pi-')
    ? (nativeIndex ??= piFiles()).find((x) => x.id === b.id)
    : undefined;
  if (b.op === 'list')
    return {
      folder: process.cwd(),
      items: [
        ...chats()
          .reverse()
          .map(({ history, snapshot, ...x }) => x),
        ...nativeIndex!.reverse().map(({ source, ...x }) => x),
      ],
    };
  if (b.id && !c && !old) throw Error('Unknown session');
  const state = c && live(c);
  if (c && state && c.snapshot !== state.output) {
    c.snapshot = state.output;
    save(c);
  }
  const history = c ? c.history + (c.snapshot || '') : old ? transcript(old.source) : '';
  if (b.op === 'read') return { history, busy: state?.busy || false };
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
    delete chat.snapshot;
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
  save(chat);
  return { id: chat.id };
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
  const secret = key(),
    sessions = new Map<string, number>();
  const server = createServer(async (req, res) => {
    res.setHeader('Cache-Control', 'no-store');
    res.setHeader(
      'Content-Security-Policy',
      "default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
    );
    const deny = () => {
      res.writeHead(403);
      res.end();
    };
    const authority = req.headers.host;
    if (![host + ':' + port, 'localhost:' + port].includes(authority || '')) return deny();
    if (req.url === '/status') {
      res.end('YYLO web');
      return;
    }
    if (req.url === '/disable' && req.method === 'POST' && req.headers['x-control'] === secret) {
      res.end();
      server.close(() => process.exit(0));
      return;
    }
    if (req.url === '/') {
      res.setHeader('Content-Type', 'text/html; charset=utf-8');
      res.end(page);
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
      const b = JSON.parse(raw),
        token = req.headers.cookie?.match(/(?:^|; *)yyweb=([a-f0-9]+)/)?.[1] || '';
      if (b.op === 'login') {
        if (!timingSafeEqual(hash(String(b.password)), hash(password))) return deny();
        const id = key();
        sessions.set(id, Date.now() + 86400000);
        res.setHeader(
          'Set-Cookie',
          'yyweb=' + id + '; HttpOnly; SameSite=Strict; Path=/; Max-Age=86400',
        );
        res.end('{}');
        return;
      }
      if ((sessions.get(token) || 0) < Date.now()) return deny();
      if (b.op === 'logout') {
        sessions.delete(token);
        res.end('{}');
        return;
      }
      res.end(JSON.stringify(dispatch(b)));
    } catch (e) {
      res.statusCode = 400;
      res.end(JSON.stringify({ error: String(e).slice(0, 400) }));
    }
  });
  server.listen(port, host, () => {
    fs.writeFileSync(control, secret, { mode: 0o600 });
    console.log(url);
  });
}
