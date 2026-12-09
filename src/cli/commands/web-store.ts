import * as fs from 'node:fs';
import * as path from 'node:path';
import { createRequire } from 'node:module';

export type Turn = { role: string; text: string };
export type Chat = {
  id: string;
  title: string;
  folder: string;
  agent: string;
  pane: string;
  transport?: 'acp';
  remoteId?: string;
  sleeping?: { models: { id: string; name: string }[]; canResume: boolean };
  activeTurn?: string;
  awaitingPrompt?: boolean;
  history: string;
  snapshot?: string;
  answer?: string;
  version?: string;
  turns?: Turn[];
  model?: string;
  cost?: number;
  source?: string;
  stamp?: number;
  created?: number;
  updated?: number;
};
type Statement = {
  run(...args: unknown[]): unknown;
  get(...args: unknown[]): any;
  all(...args: unknown[]): any[];
};
type DB = { exec(sql: string): void; prepare(sql: string): Statement };
export class Store {
  db: DB;
  // An independent SQLite lock is released by the OS even after an abrupt exit.
  // Only one daemon may recover interrupted turns for this store.
  private owner?: DB;
  constructor(home: string, exclusive = false) {
    // Load only for web serve so other CLI commands retain their Node support.
    const { DatabaseSync } = createRequire(path.join(home, 'web.cjs'))('node:sqlite');
    if (exclusive) {
      const owner: DB = new DatabaseSync(path.join(home, 'server-owner.sqlite'));
      try {
        owner.exec('BEGIN EXCLUSIVE');
      } catch {
        throw Error('Another yy web server owns this store. Choose a separate YYLO_WEB_HOME.');
      }
      this.owner = owner;
    }
    this.db = new DatabaseSync(path.join(home, 'sessions.sqlite'));
    this.db.exec(`PRAGMA busy_timeout=3000;
 CREATE TABLE IF NOT EXISTS project_selection(folder TEXT PRIMARY KEY, position INTEGER NOT NULL, agent TEXT NOT NULL, transport TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS projects(folder TEXT PRIMARY KEY,name TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS sessions(id TEXT PRIMARY KEY,folder TEXT,title TEXT,harness TEXT,model TEXT,cost_usd REAL,created INTEGER,updated INTEGER,last_seen INTEGER,unread INTEGER DEFAULT 1,stamp REAL,data TEXT NOT NULL);
 CREATE INDEX IF NOT EXISTS by_project_seen ON sessions(folder,last_seen DESC,created DESC);
 CREATE INDEX IF NOT EXISTS by_activity ON sessions(updated DESC);`);
    for (const n of fs.readdirSync(home).filter((n) => /^[a-f0-9-]{36}\.json$/.test(n))) {
      const f = path.join(home, n);
      if (this.get(n.slice(0, -5))) continue;
      try {
        const c = JSON.parse(fs.readFileSync(f, 'utf8')),
          st = fs.statSync(f);
        this.save({ ...c, created: st.birthtimeMs, updated: st.mtimeMs });
      } catch (e) {
        console.warn('Legacy import failed', n, String(e));
      }
    }
  }
  releaseOwner() {
    this.owner?.exec('ROLLBACK');
    delete this.owner;
  }
  choose(folder: string, agent: string, transport: string) {
    this.db
      .prepare(
        `INSERT OR REPLACE INTO project_selection(folder,position,agent,transport)
      SELECT ?,coalesce(max(position),0)+1,?,? FROM project_selection`,
      )
      .run(folder, agent, transport);
  }
  project(folder: string, name: string, rename = true) {
    this.db
      .prepare(
        'INSERT INTO projects VALUES (?,?) ON CONFLICT(folder) DO ' +
          (rename ? 'UPDATE SET name=excluded.name' : 'NOTHING'),
      )
      .run(folder, name);
  }
  get(id: string) {
    const row = this.db.prepare('SELECT data FROM sessions WHERE id=?').get(id);
    return row ? (JSON.parse(row.data) as Chat) : undefined;
  }
  save(c: Chat) {
    c.version = crypto.randomUUID();
    this.project(c.folder, path.basename(c.folder) || c.folder, false);
    const now = Date.now();
    this.db
      .prepare(
        `INSERT INTO sessions(id,folder,title,harness,model,cost_usd,created,updated,stamp,data) VALUES(?,?,?,?,?,?,?,?,?,?)
 ON CONFLICT(id) DO UPDATE SET title=excluded.title,model=excluded.model,cost_usd=excluded.cost_usd,updated=excluded.updated,unread=1,stamp=excluded.stamp,data=excluded.data`,
      )
      .run(
        c.id,
        c.folder,
        c.title,
        c.agent,
        c.model ?? null,
        c.cost ?? null,
        c.created ?? now,
        c.updated ?? now,
        c.stamp ?? null,
        JSON.stringify(c),
      );
  }
  metadata(c: Chat) {
    c.version = crypto.randomUUID();
    this.db
      .prepare('UPDATE sessions SET model=?,cost_usd=?,data=? WHERE id=?')
      .run(c.model ?? null, c.cost ?? null, JSON.stringify(c), c.id);
  }
  seen(id: string, read: boolean) {
    this.db
      .prepare(
        'UPDATE sessions SET unread=?,last_seen=CASE WHEN ? THEN ? ELSE last_seen END WHERE id=?',
      )
      .run(+!read, +read, Date.now(), id);
  }
  list(q: string) {
    return {
      projects: this.db
        .prepare(
          `SELECT p.folder,p.name,coalesce(c.agent,s.harness,'pi') AS agent,
        coalesce(c.transport,json_extract(s.data,'$.transport'),CASE WHEN s.id IS NULL THEN 'acp' ELSE 'legacy' END) AS transport
        FROM projects p LEFT JOIN project_selection c USING(folder)
        LEFT JOIN sessions s ON s.id=(SELECT id FROM sessions WHERE folder=p.folder ORDER BY last_seen DESC,created DESC LIMIT 1)
        ORDER BY c.position DESC,p.name COLLATE NOCASE`,
        )
        .all(),
      items: this.db
        .prepare(
          `SELECT id,folder,title,harness AS agent,coalesce(json_extract(data,'$.transport'),'legacy') AS transport,model,cost_usd AS cost,created,updated,last_seen,unread FROM sessions JOIN projects USING(folder) WHERE ?='' OR instr(lower(title||' '||folder||' '||name||' '||harness||' '||coalesce(model,'')||' '||data),lower(?))>0 ORDER BY updated DESC`,
        )
        .all(q, q),
    };
  }
  importPi(row: { id: string; title: string; folder: string; agent: string; source: string }) {
    const st = fs.statSync(row.source);
    if (this.db.prepare('SELECT stamp FROM sessions WHERE id=?').get(row.id)?.stamp === st.mtimeMs)
      return;
    const c: Chat = {
      ...row,
      pane: '',
      history: '',
      turns: [],
      stamp: st.mtimeMs,
      created: st.birthtimeMs,
      updated: st.mtimeMs,
    };
    for (const line of fs.readFileSync(row.source, 'utf8').split('\n')) {
      try {
        const entry = JSON.parse(line),
          m = entry.message;
        if (entry.type === 'session' && Date.parse(entry.timestamp))
          c.created = Date.parse(entry.timestamp);
        if (entry.type === 'model_change' && entry.modelId) c.model = entry.modelId;
        if (!['user', 'assistant'].includes(m?.role)) continue;
        if (m.model) c.model = m.model;
        const cost = m.usage?.cost?.total;
        if (Number.isFinite(cost)) c.cost = (c.cost ?? 0) + cost;
        const text =
          typeof m.content === 'string'
            ? m.content
            : m.content
                .map((part: { text?: string }) => part.text || '')
                .join('\n')
                .trim();
        if (text) c.turns!.push({ role: m.role, text });
      } catch {
        continue;
      }
    }
    c.history = c.turns!.map((t) => t.role + '\n' + t.text).join('\n\n');
    this.save(c);
  }
}
