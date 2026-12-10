import { randomUUID } from 'node:crypto';
import { realpathSync, statSync } from 'node:fs';
import { cursor, Journal } from './web-acp-journal.js';
import type { Recording } from './web-voice.js';
import { NativeSession } from './web-acp-session.js';
import type { Chat, Store } from './web-store.js';

export class NativeChats {
  private live = new Map<string, NativeSession>();
  readonly journal: Journal;
  private readonly idleMs: number;
  constructor(private store: Store) {
    const seconds = process.env.YYLO_WEB_ACP_IDLE_SECONDS ?? '600';
    if (!/^\d+$/.test(seconds) || Number(seconds) > 86400)
      throw Error('YYLO_WEB_ACP_IDLE_SECONDS must be an integer from 0 to 86400');
    this.idleMs = Number(seconds) * 1000;
    this.journal = new Journal(store);
    // Interrupted turns are history only. Never reissue a prompt on restart.
    for (const row of store.db
      .prepare("SELECT data FROM sessions WHERE json_extract(data,'$.activeTurn') IS NOT NULL")
      .all()) {
      const c: Chat = JSON.parse(row.data);
      if (c.transport !== 'acp' || !c.activeTurn) continue;
      this.journal.append(c.id, c.activeTurn, {
        type: 'error',
        text: 'Server restarted during this turn. Verify the result before continuing.',
      });
      delete c.activeTurn;
      store.metadata(c);
    }
  }
  close() {
    for (const s of this.live.values()) s.close();
  }
  async dispatch(
    b: Record<string, unknown>,
    record?: Chat,
    signal?: AbortSignal,
    voice?: Recording,
  ) {
    if (record && record.transport !== 'acp') throw Error('Start a separate native chat');
    const id = record?.id ?? randomUUID();
    const session = this.live.get(id);
    if (b.op === 'send' || b.op === 'prepare') {
      const prepare = b.op === 'prepare';
      const prompt = prepare ? '' : b.prompt;
      const model = b.model;
      if (
        typeof prompt !== 'string' ||
        (!prepare && ((!voice && !prompt.trim()) || prompt.length > 32000))
      )
        throw Error('Enter up to 32000 characters');
      if (model !== undefined && typeof model !== 'string') throw Error('Invalid model');
      const agent = b.agent || record?.agent;
      if (voice && (prepare || agent !== 'antigravity'))
        throw Error('Voice requires native Antigravity');
      if (agent !== 'pi' && agent !== 'antigravity') throw Error('Choose Pi or Antigravity');
      const folder = realpathSync(String(b.folder || record?.folder || process.cwd()));
      if (
        !statSync(folder).isDirectory() ||
        (folder !== realpathSync(process.cwd()) &&
          !this.store.db.prepare('SELECT 1 FROM projects WHERE folder=?').get(folder))
      )
        throw Error('Register this project first');
      if (b.fork === 'yes' || (record && (record.folder !== folder || record.agent !== agent)))
        throw Error('Start a new chat to change project or backend');
      if (!session && this.live.size >= 32)
        throw Error('Too many live agents. Close an idle native session.');
      const s =
        session ??
        new NativeSession(
          record ?? {
            id,
            agent,
            folder,
            title: prepare
              ? 'New ' + agent + ' conversation'
              : prompt.trim().slice(0, 65) || 'Voice message',
            ...(prepare ? { awaitingPrompt: true } : {}),
            transport: 'acp',
            pane: '',
            history: '',
          },
          this.store,
          this.journal,
          () => this.live.delete(id),
          this.idleMs,
        );
      this.live.set(id, s);
      if (prepare) s.prepare();
      else if (voice) await s.sendVoice(prompt, model, voice, signal);
      else s.send(prompt, model);
      return { id };
    }
    if (!record) throw Error('Choose a native chat');
    if (b.op === 'stop') {
      if (!b.setupOnly || session?.preparing) session?.stop();
      return {};
    }
    if (b.op === 'close') {
      session?.close('Session closed.');
      return {};
    }
    if (b.op === 'permission') {
      if (!session || typeof b.requestId !== 'string' || typeof b.optionId !== 'string')
        throw Error('Invalid permission request');
      session.decide(b.requestId, b.optionId);
      return {};
    }
    if (b.op === 'detail') return this.journal.detail(id, cursor(b.seq), cursor(b.offset ?? 0));
    if (b.op !== 'events') throw Error('Use native chat controls');
    const after = b.after === undefined ? undefined : cursor(b.after);
    const before = b.before === undefined ? undefined : cursor(b.before);
    if (after !== undefined && before !== undefined) throw Error('Choose one cursor');
    let page = this.journal.page(id, after, before);
    if (!page.events.length && after !== undefined && b.wait === true) {
      await this.journal.wait(id, signal);
      page = this.journal.page(id, after);
    }
    if (b.seen !== 'no' && !signal?.aborted) this.store.seen(id, true);
    const current = this.live.get(id);
    const saved = current?.chat ?? this.store.get(id) ?? record;
    return {
      ...page,
      busy: !!current?.busy,
      preparing: !!current?.preparing,
      offline: !current,
      permissions: current?.permissions ?? [],
      sleeping: !!saved.sleeping,
      canResume: saved.sleeping?.canResume,
      models: current?.models ?? saved.sleeping?.models ?? [],
      model: saved.model,
    };
  }
}
