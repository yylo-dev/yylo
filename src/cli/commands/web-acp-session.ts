import { spawn, type ChildProcessByStdio } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { Readable, Writable } from 'node:stream';
import type {
  ClientConnection,
  RequestPermissionRequest,
  RequestPermissionResponse,
  SessionUpdate,
  SessionConfigOption,
} from '@agentclientprotocol/sdk/unstable';
import type { Chat, Store } from './web-store.js';
import type { Recording } from './web-voice.js';
import { chunks, Journal } from './web-acp-journal.js';

const denied: RequestPermissionResponse = { outcome: { outcome: 'cancelled' } };
type Decision = {
  requestId: string;
  toolCall: RequestPermissionRequest['toolCall'];
  options: RequestPermissionRequest['options'];
};
type Pending = { decision: Decision; finish: (choice: string) => void };
const clean = <T>(value: T): T =>
  JSON.parse(JSON.stringify(value, (key, v) => (key === '_meta' ? undefined : v)));

// Each instance owns exactly one process. Browser lifetimes never own turns.
export class NativeSession {
  private child: ChildProcessByStdio<Writable, Readable, null> | undefined;
  private conn: ClientConnection | undefined;
  private timer: NodeJS.Timeout | undefined;
  private flushTimer: NodeJS.Timeout | undefined;
  private text = '';
  private retainedBytes = 0;
  preparing = false;
  private accepting = false;
  private cancelling = false;
  private closed = false;
  private configId: string | undefined;
  private tools = new Map<string, Record<string, string>>();
  private pending = new Map<string, Pending>();
  models: { id: string; name: string }[] = [];
  constructor(
    readonly chat: Chat,
    private store: Store,
    private journal: Journal,
    private remove: () => void,
    private idleMs: number,
  ) {}
  get busy() {
    return !!this.chat.activeTurn;
  }
  get permissions() {
    return [...this.pending.values()].map((p) => p.decision);
  }

  private arm(ms: number, reason: string) {
    clearTimeout(this.timer);
    this.timer = setTimeout(() => this.close(reason), ms).unref();
  }
  private audio = false;
  private canResume = false;
  private idle() {
    clearTimeout(this.timer);
    const release = () => {
      if (this.closed || this.busy) return;
      this.chat.sleeping = { models: this.models, canResume: this.canResume };
      this.store.metadata(this.chat);
      this.close();
    };
    if (this.idleMs === 0) release();
    else this.timer = setTimeout(release, this.idleMs).unref();
  }
  private flush() {
    clearTimeout(this.flushTimer);
    this.flushTimer = undefined;
    if (this.text && this.chat.activeTurn) {
      for (const text of chunks(this.text, 2000))
        this.journal.append(this.chat.id, this.chat.activeTurn, { type: 'assistant', text });
    }
    this.text = '';
  }
  private emit(event: Record<string, unknown>) {
    this.flush();
    if (this.chat.activeTurn) this.journal.append(this.chat.id, this.chat.activeTurn, event);
  }
  private configure(options?: SessionConfigOption[] | null) {
    const c = options?.find((o) => o.category === 'model' || o.id === 'model');
    if (c?.type !== 'select') return;
    this.configId = c.id;
    this.models = c.options
      .flatMap((o) => ('options' in o ? o.options : [o]))
      .slice(0, 512)
      .map((o) => ({ id: o.value, name: o.name }));
    this.chat.model = c.currentValue;
    this.store.metadata(this.chat);
  }
  private update(session: string, u: SessionUpdate) {
    if (this.closed || session !== this.chat.remoteId) return;
    if (u.sessionUpdate === 'config_option_update') {
      this.configure(u.configOptions);
      this.journal.wake(this.chat.id);
      return;
    }
    if (!this.accepting || this.cancelling) return; // load may replay the entire transcript
    if (
      !['agent_message_chunk', 'tool_call', 'tool_call_update', 'plan', 'usage_update'].includes(
        u.sessionUpdate,
      )
    )
      return;
    // Bound persistent output even if a peer streams small frames indefinitely.
    this.retainedBytes += Buffer.byteLength(JSON.stringify(u));
    if (this.retainedBytes > 64 * 1024 * 1024) {
      this.close('Turn stopped at the 64 MiB output limit. Earlier output is retained.');
      return;
    }
    switch (u.sessionUpdate) {
      case 'agent_message_chunk':
        if (u.content.type !== 'text') return;
        this.text += u.content.text;
        if (this.text.length >= 2000) this.flush();
        // Leave room for network delivery and the browser’s animation-frame batch.
        else this.flushTimer ??= setTimeout(() => this.flush(), 8);
        break;
      case 'tool_call':
      case 'tool_call_update': {
        if (u.toolCallId.length > 512) return;
        const header = this.tools.get(u.toolCallId) ?? {};
        for (const k of ['title', 'kind', 'status'] as const)
          if (u[k]) header[k] = u[k]!.slice(0, 500);
        if (this.tools.size < 1024) this.tools.set(u.toolCallId, header);
        this.emit({ type: 'tool', toolCall: { ...u, ...header } });
        break;
      }
      case 'plan':
        this.emit({ type: 'plan', entries: u.entries });
        break;
      case 'usage_update':
        if (u.cost?.currency === 'USD') {
          this.chat.cost = u.cost.amount;
          this.store.metadata(this.chat);
        }
        this.emit({ type: 'usage', usage: { used: u.used, size: u.size, cost: u.cost } });
        break;
    }
  }

  private permission(
    p: RequestPermissionRequest,
    signal: AbortSignal,
  ): Promise<RequestPermissionResponse> | RequestPermissionResponse {
    if (
      !this.accepting ||
      this.cancelling ||
      signal.aborted ||
      p.sessionId !== this.chat.remoteId ||
      this.pending.size >= 8
    )
      return denied;
    const requestId = randomUUID();
    const decision = clean({
      requestId,
      toolCall: p.toolCall,
      options: p.options.filter((o) => ['allow_once', 'reject_once'].includes(o.kind)),
    });
    if (
      JSON.stringify(decision).length > 15000 ||
      new Set(p.options.map((o) => o.optionId)).size !== p.options.length
    ) {
      this.emit({ type: 'status', text: 'Denied an oversized or ambiguous permission request.' });
      return denied;
    }
    return new Promise((resolve) => {
      const cancel = () => finish('');
      const timer = setTimeout(cancel, 120000).unref();
      const finish = (choice: string) => {
        if (!this.pending.delete(requestId)) return;
        clearTimeout(timer);
        signal.removeEventListener('abort', cancel);
        resolve(choice ? { outcome: { outcome: 'selected', optionId: choice } } : denied);
        this.emit({ type: 'resolved', requestId, optionId: choice });
      };
      this.pending.set(requestId, { decision, finish });
      signal.addEventListener('abort', cancel, { once: true });
      this.emit({ type: 'permission', ...decision });
    });
  }
  decide(requestId: string, choice: string) {
    const p = this.pending.get(requestId);
    if (
      !p ||
      typeof choice !== 'string' ||
      (choice && !p.decision.options.some((o) => o.optionId === choice))
    )
      throw Error('Expired or invalid permission choice');
    p.finish(choice);
  }
  private denyAll() {
    for (const p of this.pending.values()) p.finish('');
  }

  private async open() {
    const { projectChildEnvironment } = await import('../../core/config.js');
    let env: NodeJS.ProcessEnv;
    try {
      env = await projectChildEnvironment(this.chat.folder);
    } catch {
      // Configuration and resolver diagnostics can contain private project data.
      this.close(
        'Cannot load the project environment. Check YYLO configuration and file permissions.',
      );
      return;
    }
    const sdk = await import('@agentclientprotocol/sdk/unstable');
    if (this.closed) return;
    const pi = this.chat.agent === 'pi';
    const bin = pi
      ? process.env.YYLO_PI_ACP_BIN || 'pi-acp'
      : process.env.YYLO_ANTIGRAVITY_BIN || 'agy';
    const child = (this.child = spawn(bin, pi ? [] : ['acp'], {
      cwd: this.chat.folder,
      env,
      stdio: ['pipe', 'pipe', 'ignore'],
      detached: process.platform !== 'win32',
    }));
    child.once('error', () =>
      this.close(
        pi
          ? 'Cannot start pi-acp. Install pi-acp and Pi or configure YYLO_PI_ACP_BIN.'
          : 'Cannot start agy acp. Install Antigravity or configure YYLO_ANTIGRAVITY_BIN.',
      ),
    );
    child.stdin.on('error', () => this.close('Agent input closed.'));
    const stream = sdk.ndJsonStream(
      Writable.toWeb(child.stdin) as unknown as WritableStream<Uint8Array>,
      Readable.toWeb(child.stdout) as ReadableStream<Uint8Array>,
      { maxMessageBytes: 32 * 1024 * 1024 },
    );
    // The SDK strips obsolete model fields when decoding session responses.
    // Read just this legacy capability before normal SDK validation.
    stream.readable = stream.readable.pipeThrough(
      new TransformStream({
        transform: (frame, controller) => {
          if ('result' in frame && !this.accepting) {
            const legacy = (
              frame.result as {
                models?: {
                  currentModelId?: string;
                  availableModels?: { modelId: string; name: string }[];
                };
              } | null
            )?.models;
            if (
              Array.isArray(legacy?.availableModels) &&
              typeof legacy.currentModelId === 'string'
            ) {
              this.models = legacy.availableModels
                .slice(0, 512)
                .filter((m) => typeof m?.modelId === 'string' && typeof m.name === 'string')
                .map((m) => ({ id: m.modelId, name: m.name }));
              this.chat.model = legacy.currentModelId;
            }
          }
          controller.enqueue(frame);
        },
      }),
    );
    const conn = (this.conn = sdk
      .client()
      .onNotification('session/update', ({ params }) =>
        this.update(params.sessionId, params.update),
      )
      .onRequest('session/request_permission', ({ params, signal }) =>
        this.permission(params, signal),
      )
      .connect(stream));
    void conn.closed.then(() => this.close('Agent disconnected. Check installation and sign-in.'));
    const init = await conn.agent.request('initialize', {
      protocolVersion: 1,
      clientCapabilities: {},
      clientInfo: { name: 'yylo', version: '1' },
    });
    if (init.protocolVersion !== 1) {
      this.close('Unsupported ACP protocol version.');
      return;
    }
    this.audio = init.agentCapabilities?.promptCapabilities?.audio === true;
    this.canResume = !!(
      init.agentCapabilities?.sessionCapabilities?.resume || init.agentCapabilities?.loadSession
    );
    const params = { cwd: this.chat.folder, mcpServers: [] };
    const sessionId = this.chat.remoteId;
    let opened: { configOptions?: SessionConfigOption[] | null };
    if (!sessionId) {
      const fresh = await conn.agent.request<
        import('@agentclientprotocol/sdk/unstable').NewSessionResponse
      >('session/new', params);
      if (!fresh.sessionId?.trim()) throw Error('No session');
      this.chat.remoteId = fresh.sessionId;
      opened = fresh;
    } else if (init.agentCapabilities?.sessionCapabilities?.resume) {
      opened = await conn.agent.request<typeof opened>('session/resume', { ...params, sessionId });
    } else if (init.agentCapabilities?.loadSession) {
      opened = await conn.agent.request<typeof opened>('session/load', { ...params, sessionId });
    } else {
      this.close('This agent cannot restore the saved session. Start a new chat to continue.');
      return;
    }
    if (this.closed) return;
    this.configure(opened.configOptions);
    this.store.metadata(this.chat);
  }

  // Explicit model discovery owns the same session as the next prompt. It never
  // submits a synthetic turn to the provider or grants tool permissions.
  prepare() {
    if (this.busy || this.closed) throw Error('Wait for the current turn or cancel it');
    if (this.conn) return;
    this.preparing = true;
    delete this.chat.sleeping;
    this.chat.activeTurn = randomUUID();
    this.store.save(this.chat);
    this.journal.wake(this.chat.id);
    this.arm(45000, 'Agent setup timed out. Check installation and sign-in.');
    void this.open()
      .then(() => {
        if (this.closed) return;
        this.preparing = false;
        delete this.chat.activeTurn;
        this.store.metadata(this.chat);
        this.idle();
        this.journal.wake(this.chat.id);
      })
      .catch(() =>
        this.close('Could not connect. Check the agent installation, sign-in and saved session.'),
      );
  }

  // Do not acknowledge a recording until the actual connection has negotiated
  // audio, including after sleep. The browser keeps its preview on setup failure.
  async sendVoice(
    prompt: string,
    model: string | undefined,
    voice: Recording,
    signal?: AbortSignal,
  ) {
    if (this.busy || this.closed) throw Error('Wait for the current turn or cancel it');
    // A rejected first recording stays in the composer. Publish the new chat
    // only when accepted, so retries cannot create empty sessions or idle agents.
    const fresh = !this.conn && !this.store.get(this.chat.id);
    if (!this.conn) {
      model ||= this.chat.model;
      this.preparing = true;
      delete this.chat.sleeping;
      if (!fresh) {
        this.chat.activeTurn = randomUUID();
        this.store.save(this.chat);
        this.journal.wake(this.chat.id);
      }
      this.arm(45000, 'Agent setup timed out.');
      try {
        await this.open();
      } catch {
        this.close('Could not connect to Antigravity. Check installation and sign-in.');
      }
      if (this.closed)
        throw Error('Could not open the Antigravity session. Recording was not sent.');
      this.preparing = false;
      delete this.chat.activeTurn;
      if (!fresh) {
        this.store.metadata(this.chat);
        this.journal.wake(this.chat.id);
      }
    }
    if (
      !this.audio ||
      signal?.aborted ||
      (model && model !== this.chat.model && !this.models.some((m) => m.id === model))
    ) {
      if (fresh) this.close();
      else this.idle();
      throw Error(
        !this.audio
          ? 'This Antigravity connection does not advertise audio. Update the agent or send text instead.'
          : signal?.aborted
            ? 'Voice send cancelled'
            : 'Model unavailable. Choose another model.',
      );
    }
    this.send(prompt, model, voice);
  }

  send(prompt: string, model?: string, voice?: Recording) {
    if (this.busy || this.closed) throw Error('Wait for the current turn or cancel it');
    if (this.chat.awaitingPrompt) {
      this.chat.title = prompt.trim().slice(0, 65) || 'Voice message';
      delete this.chat.awaitingPrompt;
    }
    delete this.chat.sleeping;
    this.chat.activeTurn = randomUUID();
    this.store.save(this.chat);
    if (voice)
      this.journal.append(
        this.chat.id,
        this.chat.activeTurn,
        { type: 'voice', text: 'Voice message · ' + voice.seconds + ' s' },
        voice,
      );
    for (const text of chunks(prompt, 2000)) this.emit({ type: 'user', text });
    this.retainedBytes = 0;
    this.tools.clear();
    this.cancelling = false;
    this.arm(45000, 'Agent setup timed out. Check installation and sign-in.');
    void this.run(prompt, model, voice).catch(() =>
      this.close(
        this.chat.agent === 'pi'
          ? 'Pi ACP request failed. Check Pi sign-in, adapter version, model and saved session availability.'
          : 'Antigravity ACP request failed. Check agy acp --login, model and saved session availability.',
      ),
    );
  }
  private async run(prompt: string, model?: string, voice?: Recording) {
    if (!this.conn) {
      model ||= this.chat.model;
      await this.open();
    }
    if (this.closed) return;
    const agent = this.conn!.agent;
    const sessionId = this.chat.remoteId!;
    if (model && model !== this.chat.model) {
      if (!this.models.some((m) => m.id === model)) {
        this.end('error', 'Model unavailable. Choose an advertised model.');
        return;
      }
      if (this.configId)
        await agent.request('session/set_config_option', {
          sessionId,
          configId: this.configId,
          value: model,
        });
      else await agent.request('session/set_model', { sessionId, modelId: model });
      if (this.closed) return;
      this.chat.model = model;
      this.store.metadata(this.chat);
    }
    this.accepting = true;
    this.arm(2 * 60 * 60 * 1000, 'Turn timed out.');
    const result = await agent.request('session/prompt', {
      sessionId,
      prompt: [
        ...(prompt.trim() ? [{ type: 'text' as const, text: prompt }] : []),
        ...(voice
          ? [
              {
                type: 'audio' as const,
                mimeType: voice.mimeType,
                data: Buffer.from(voice.bytes).toString('base64'),
              },
            ]
          : []),
      ],
    });
    if (this.closed) return;
    if (result.usage) this.emit({ type: 'usage', usage: result.usage });
    this.end('status', this.cancelling ? 'cancelled' : result.stopReason);
  }
  stop() {
    if (!this.busy || this.cancelling) return;
    this.cancelling = true;
    this.denyAll();
    if (!this.accepting) {
      this.close('cancelled');
      return;
    }
    this.arm(2500, 'cancelled');
    void this.conn!.agent.notify('session/cancel', { sessionId: this.chat.remoteId! }).catch(() =>
      this.close('cancelled'),
    );
  }
  private end(type: string, text: string) {
    this.accepting = false;
    this.denyAll();
    this.emit({ type, text });
    delete this.chat.activeTurn;
    this.store.metadata(this.chat);
    if (!this.closed) this.idle();
  }
  close(reason = 'Server stopped.') {
    if (this.closed) return;
    this.closed = true;
    clearTimeout(this.timer);
    this.remove();
    this.conn?.close();
    const child = this.child;
    if (child?.pid) {
      const kill = (signal: NodeJS.Signals) => {
        try {
          if (process.platform === 'win32') child.kill(signal);
          else process.kill(-child.pid!, signal);
        } catch {
          /* already exited */
        }
      };
      kill('SIGTERM');
      setTimeout(() => kill('SIGKILL'), 1500);
    }
    if (this.busy)
      this.end(this.cancelling ? 'status' : 'error', this.cancelling ? 'cancelled' : reason);
    this.journal.wake(this.chat.id);
  }
}
