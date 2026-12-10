import type { Voice } from './web-voice.js';
import type { Store } from './web-store.js';

// Small immutable event pages keep large tool output off the replay path.
// Split detail into independently readable pieces, including across emoji.
export function* chunks(text: string, size: number) {
  for (let i = 0; i < text.length; ) {
    let end = Math.min(i + size, text.length);
    if (end < text.length && /[\uD800-\uDBFF]/.test(text[end - 1]!)) end--;
    yield text.slice(i, end);
    i = end;
  }
}

export function cursor(value: unknown) {
  if (typeof value !== 'number' || !Number.isSafeInteger(value) || value < 0)
    throw Error('Invalid event cursor');
  return value;
}

export class Journal {
  private readonly listeners = new Map<string, Set<() => void>>();
  constructor(private readonly store: Store) {
    store.db.exec(`
      CREATE TABLE IF NOT EXISTS acp_events(
        chat TEXT, seq INTEGER, data TEXT NOT NULL, PRIMARY KEY(chat,seq));
      CREATE TABLE IF NOT EXISTS acp_voice(chat TEXT, seq INTEGER, mimeType TEXT NOT NULL, bytes BLOB NOT NULL, PRIMARY KEY(chat,seq));
      CREATE TABLE IF NOT EXISTS acp_detail(
        chat TEXT, seq INTEGER, offset INTEGER, data TEXT NOT NULL, PRIMARY KEY(chat,seq,offset));
    `);
  }

  voice(id: string, seq: number): Voice | undefined {
    return this.store.db
      .prepare('SELECT mimeType,bytes FROM acp_voice WHERE chat=? AND seq=?')
      .get(id, seq);
  }
  append(id: string, turnId: string, event: Record<string, unknown>, voice?: Voice) {
    const db = this.store.db;
    const full = JSON.stringify(event, (key, value) => (key === '_meta' ? undefined : value));
    let data = full;
    if (full.length > 16384) {
      const t = event.toolCall as Record<string, string> | undefined;
      data = JSON.stringify({
        type: event.type,
        truncated: true,
        requestId: event.requestId,
        toolCall: t && {
          toolCallId: t.toolCallId,
          title: t.title?.slice(0, 300),
          kind: t.kind,
          status: t.status,
        },
        text:
          typeof event.text === 'string' ? event.text.slice(0, 2000) : 'Large event. Open details.',
      });
    }
    db.exec('BEGIN IMMEDIATE');
    try {
      const seq = Number(
        db.prepare('SELECT coalesce(max(seq),0)+1 AS n FROM acp_events WHERE chat=?').get(id).n,
      );
      db.prepare('INSERT INTO acp_events VALUES(?,?,?)').run(
        id,
        seq,
        JSON.stringify({ ...JSON.parse(data), turnId }),
      );
      if (voice)
        db.prepare('INSERT INTO acp_voice VALUES(?,?,?,?)').run(
          id,
          seq,
          voice.mimeType,
          voice.bytes,
        );
      if (data !== full) {
        const insert = db.prepare('INSERT INTO acp_detail VALUES(?,?,?,?)');
        let offset = 0;
        for (const part of chunks(full, 32768)) {
          insert.run(id, seq, offset, part);
          offset += part.length;
        }
      }
      db.prepare('UPDATE sessions SET updated=?,unread=1 WHERE id=?').run(Date.now(), id);
      db.exec('COMMIT');
    } catch (e) {
      db.exec('ROLLBACK');
      throw e;
    }
    this.wake(id);
  }

  detail(id: string, seq: number, offset: number) {
    const rows = this.store.db
      .prepare(
        'SELECT offset,data FROM acp_detail WHERE chat=? AND seq=? AND offset>=? ORDER BY offset LIMIT 2',
      )
      .all(id, seq, offset);
    if (rows[0]?.offset !== offset) throw Error('Unknown detail page');
    return { text: rows[0].data, next: rows[1]?.offset ?? null };
  }

  page(id: string, after?: number, before?: number) {
    const forward = after !== undefined;
    const rows = this.store.db
      .prepare(
        `SELECT seq,data FROM acp_events WHERE chat=? AND seq ${forward ? '>' : '<'} ? ORDER BY seq ${forward ? 'ASC' : 'DESC'} LIMIT 101`,
      )
      .all(id, after ?? before ?? Number.MAX_SAFE_INTEGER);
    const events = rows.slice(0, 100).map((row) => ({ seq: row.seq, ...JSON.parse(row.data) }));
    return { events: forward ? events : events.reverse(), more: rows.length > 100 };
  }

  wake(id: string) {
    for (const fn of this.listeners.get(id) ?? []) fn();
  }
  wait(id: string, signal?: AbortSignal) {
    if (signal?.aborted) return Promise.resolve();
    const set = this.listeners.get(id) ?? new Set<() => void>();
    if (set.size >= 32 || this.listeners.size >= 256) throw Error('Too many waiting readers');
    this.listeners.set(id, set);
    return new Promise<void>((resolve) => {
      const done = () => {
        clearTimeout(timer);
        signal?.removeEventListener('abort', done);
        set.delete(done);
        if (!set.size) this.listeners.delete(id);
        resolve();
      };
      const timer = setTimeout(done, 15000);
      set.add(done);
      signal?.addEventListener('abort', done, { once: true });
    });
  }
}
