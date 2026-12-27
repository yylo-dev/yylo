// Shared by the stdout service and the Pi provider. Only the current prompt crosses ACP.
import { spawn } from 'node:child_process';
import { writeFileSync } from 'node:fs';
import { createInterface } from 'node:readline';
import { parseArgs } from 'node:util';
import { pathToFileURL } from 'node:url';

const cancelled = { outcome: { outcome: 'cancelled' } };
const hint =
  'Check that YYLO_ANTIGRAVITY_BIN points to the Antigravity CLI supporting agy acp (not the editor launcher).';

export class Antigravity {
  pending = new Map();
  next = 0;

  constructor({
    cwd = process.cwd(),
    session,
    model,
    sessionFile,
    onSession,
    permission,
    diagnostic = () => {},
  } = {}) {
    Object.assign(this, { cwd, session, model, sessionFile, onSession, permission, diagnostic });
  }

  send(frame) {
    if (this.closed || !this.child?.stdin?.writable) return;
    this.child.stdin.write(JSON.stringify({ jsonrpc: '2.0', ...frame }) + '\n');
  }

  request(method, params) {
    const id = ++this.next;
    return new Promise((resolve, reject) => {
      const timer =
        method === 'session/prompt'
          ? undefined
          : setTimeout(() => this.close(new Error(method + ' timed out. ' + hint)), 30000);
      this.pending.set(id, { resolve, reject, timer, method });
      this.send({ id, method, params });
    });
  }

  async receive(line) {
    const { jsonrpc, method, params, id, result, error } = JSON.parse(line);
    if (jsonrpc !== '2.0') throw new Error('Invalid ACP response. ' + hint);
    if (!method) {
      const call = this.pending.get(id);
      if (!call) return;
      this.pending.delete(id);
      clearTimeout(call.timer);
      if (error || result == null) {
        const login = error?.code === -32000 ? ' Sign in with agy acp --login.' : '';
        call.reject(new Error(call.method + ': ' + (error?.message || 'missing result') + login));
      } else call.resolve(result);
      return;
    }
    if (id !== undefined) {
      if (method !== 'session/request_permission') {
        this.send({ id, error: { code: -32601, message: 'Unsupported client method' } });
        return;
      }
      let choice;
      const active = this.active;
      if (active && params.sessionId === this.session && this.permission) {
        choice = await this.permission(params, active.signal);
      }
      if (this.closed) return;
      const selected =
        active &&
        active === this.active &&
        params.options?.some((o) => o.optionId === choice && o.kind === 'allow_once');
      if (!selected) this.diagnostic('Antigravity permission declined');
      this.send({
        id,
        result: selected ? { outcome: { outcome: 'selected', optionId: choice } } : cancelled,
      });
      return;
    }
    // session/load can replay history. Ignore it, other sessions and private reasoning.
    if (method !== 'session/update' || !this.active || params.sessionId !== this.session) return;
    const update = params.update;
    if (update.sessionUpdate === 'agent_message_chunk' && update.content?.type === 'text') {
      this.active.text(update.content.text);
    } else if (['tool_call', 'tool_call_update'].includes(update.sessionUpdate)) {
      this.diagnostic([update.title || update.toolCallId, update.status].filter(Boolean).join(' '));
    }
  }

  async start() {
    const bin =
      process.env.YYLO_AGY_BIN || process.env.YYLO_ANTIGRAVITY_BIN || process.env.PI_AGY_BIN || 'agy';
    const child = (this.child = spawn(bin, ['acp'], { cwd: this.cwd }));
    child.on('error', (e) => this.close(new Error(e.message + '. ' + hint)));
    child.stdin.on('error', (e) => this.close(e));
    child.stderr.setEncoding('utf8').on('data', (chunk) => this.diagnostic(chunk));
    const lines = createInterface({ input: child.stdout });
    lines.on('line', (line) => {
      if (!this.closed && line.trim())
        this.receive(line).catch((e) => this.close(new Error('ACP: ' + e.message + '. ' + hint)));
    });
    lines.on('error', (e) => this.close(e));
    lines.on('close', () => this.close(new Error('Antigravity closed stdout. ' + hint)));
    const init = await this.request('initialize', {
      protocolVersion: 1,
      clientCapabilities: {},
      clientInfo: { name: 'yylo', version: '1' },
    });
    if (init.protocolVersion !== 1) throw new Error('Unsupported ACP version');
    const params = { cwd: this.cwd, mcpServers: [] };
    const opened = this.session
      ? await this.request(
          init.agentCapabilities?.sessionCapabilities?.resume ? 'session/resume' : 'session/load',
          { ...params, sessionId: this.session },
        )
      : await this.request('session/new', params);
    this.session ||= opened.sessionId;
    if (typeof this.session !== 'string' || !this.session.trim())
      throw new Error('Missing ACP session ID');
    if (this.model && this.model !== 'auto') {
      const config = opened.configOptions?.find((o) => o.category === 'model' || o.id === 'model');
      if (config)
        await this.request('session/set_config_option', {
          sessionId: this.session,
          configId: config.id,
          value: this.model,
        });
      else
        await this.request('session/set_model', { sessionId: this.session, modelId: this.model });
    }
    if (this.sessionFile) writeFileSync(this.sessionFile, this.session + '\n', { mode: 0o600 });
    this.onSession?.(this.session);
  }

  async prompt(prompt, text, signal) {
    if (this.busy || this.closed) throw new Error('Antigravity session busy or closed');
    this.busy = true;
    const abort = () => {
      if (this.active && !this.closed)
        this.send({ method: 'session/cancel', params: { sessionId: this.session } });
      this.close(new Error('Antigravity cancelled'), true);
    };
    signal?.addEventListener('abort', abort);
    try {
      signal?.throwIfAborted();
      if (!this.child) await this.start();
      signal?.throwIfAborted();
      this.active = { text, signal };
      const { stopReason } = await this.request('session/prompt', {
        sessionId: this.session,
        prompt,
      });
      if (stopReason !== 'end_turn') throw new Error('Antigravity stopped: ' + stopReason);
    } catch (e) {
      this.close(e);
      throw e;
    } finally {
      signal?.removeEventListener('abort', abort);
      this.active = undefined;
      this.busy = false;
    }
  }

  close(error = new Error('Antigravity closed'), cancelling = false) {
    if (this.closed) return;
    this.closed = true;
    for (const call of this.pending.values()) {
      clearTimeout(call.timer);
      call.reject(error);
    }
    this.pending.clear();
    const child = this.child;
    if (!child) return;
    child.stdin.end();
    const terminate = () => {
      if (child.exitCode === null && !child.signalCode) child.kill();
    };
    if (cancelling) setTimeout(terminate, 200).unref();
    else terminate();
    setTimeout(() => {
      if (child.exitCode === null && !child.signalCode) child.kill('SIGKILL');
    }, 1500).unref();
  }
}

async function main() {
  const { values } = parseArgs({
    options: {
      model: { type: 'string' },
      session: { type: 'string' },
      'session-file': { type: 'string' },
      'capture-file': { type: 'string' },
    },
  });
  const client = new Antigravity({
    ...values,
    sessionFile: values['session-file'],
    diagnostic: (s) => console.error(s.trimEnd()),
  });
  const controller = new AbortController();
  for (const name of ['SIGINT', 'SIGTERM'])
    process.once(name, () => {
      process.exitCode = name === 'SIGINT' ? 130 : 143;
      controller.abort();
      process.stdin.destroy();
    });
  try {
    let text = '';
    for await (const chunk of process.stdin.setEncoding('utf8')) text += chunk;
    if (!text.trim()) throw new Error('Expected a prompt on stdin');
    const capture = values['capture-file'];
    let result = '';
    await client.prompt(
      [{ type: 'text', text }],
      (delta) => {
        if (capture) result += delta;
        process.stdout.write(delta);
      },
      controller.signal,
    );
    if (capture)
      writeFileSync(
        capture,
        JSON.stringify({
          type: 'result',
          result,
          session_id: client.session,
        }),
        { mode: 0o600 },
      );
  } finally {
    client.close();
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main().catch((e) => {
    console.error(e.message);
    process.exitCode ||= 1;
  });
}
