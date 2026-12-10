import morphdom from 'morphdom';
import remend from 'remend';
import MarkdownIt from 'markdown-it';
import hljs from 'highlight.js/lib/core';
import typescript from 'highlight.js/lib/languages/typescript';
import javascript from 'highlight.js/lib/languages/javascript';
import python from 'highlight.js/lib/languages/python';
import bash from 'highlight.js/lib/languages/bash';
import json from 'highlight.js/lib/languages/json';
import diff from 'highlight.js/lib/languages/diff';

for (const [name, grammar] of Object.entries({ typescript, javascript, python, bash, json, diff }))
  hljs.registerLanguage(name, grammar);

// This renderer is the only HTML sink. Disable raw HTML and image requests,
// allow explicit web links only, and never derive HTML from tool metadata.
const md = new MarkdownIt({
  html: false,
  highlight(code, lang) {
    if (code.length > 16000 || !lang || !hljs.getLanguage(lang)) return '';
    return hljs.highlight(code, { language: lang, ignoreIllegals: true }).value;
  },
}).disable('image');
md.validateLink = (url) =>
  /^(?:https?:\/\/|file:\/\/\/)/i.test(url) || url === 'streamdown:incomplete-link';
md.renderer.rules.link_open = (tokens, i, options, _env, self) => {
  tokens[i]!.attrSet('target', '_blank');
  tokens[i]!.attrSet('rel', 'noopener noreferrer');
  return self.renderToken(tokens, i, options);
};

// Convert non-web references in a detached tree before anything becomes interactive.
// Paths are inert text. No browser navigation or server filesystem request is issued.
function markdown(text: string, streaming: boolean) {
  const content = el('div', '', 'markdown');
  content.innerHTML = md.render(streaming ? remend(text) : text);
  for (const link of Array.from(content.querySelectorAll('a'))) {
    const href = link.getAttribute('href') || '';
    if (/^https?:\/\//i.test(href)) continue;
    const local = /^file:\/\/\//i.test(href);
    const label = local ? el('button') : el('span');
    label.append(...Array.from(link.childNodes));
    if (local) {
      let path = href.slice(7);
      try {
        path = decodeURIComponent(path);
      } catch {
        /* Preserve malformed escapes literally. */
      }
      label.className = 'file-ref';
      label.setAttribute('type', 'button');
      label.dataset.path = path;
      label.title = 'Show path · ' + path;
    }
    link.replaceWith(label);
  }
  for (const code of Array.from(content.querySelectorAll('pre > code'))) {
    const pre = code.parentElement!;
    const bar = el('div', '', 'code-bar');
    const copy = el('button', 'Copy', 'copy-code');
    copy.type = 'button';
    copy.setAttribute('aria-label', 'Copy code');
    bar.append(el('span', code.className.replace(/^language-/, '') || 'Code'), copy);
    pre.before(bar);
  }
  return content;
}

export function el<K extends keyof HTMLElementTagNameMap>(tag: K, text = '', cls = '') {
  const n = document.createElement(tag);
  n.textContent = text;
  n.className = cls;
  return n;
}
export function button(text: string, action: () => void) {
  const b = el('button', text);
  b.type = 'button';
  b.onclick = action;
  return b;
}
type Tool = {
  toolCallId: string;
  title?: string;
  kind?: string;
  status?: string;
  rawInput?: unknown;
  rawOutput?: unknown;
  locations?: unknown;
  content?: Array<{
    type: string;
    path?: string;
    oldText?: string;
    newText?: string;
    content?: { text?: string };
  }>;
};
export type EventRow = {
  seq: number;
  turnId: string;
  type: string;
  text?: string;
  truncated?: boolean;
  toolCall?: Tool;
  optionId?: string;
  entries?: unknown;
  usage?: Record<string, unknown>;
};
export type Permission = {
  requestId: string;
  toolCall: Tool;
  options: Array<{ optionId: string; name: string; kind: string }>;
};
export type Detail = (
  seq: number,
  offset: number,
) => Promise<{ text: string; next: number | null }>;
const pretty = (value: unknown) =>
  typeof value === 'string' ? value : JSON.stringify(value, null, 2);
function field(parent: HTMLElement, label: string, value: unknown, cls = '') {
  if (value == null) return;
  parent.append(el('small', label), el('pre', pretty(value), cls));
}
export function toolBody(parent: HTMLElement, t: Tool) {
  field(parent, 'Input', t.rawInput);
  field(parent, 'Locations', t.locations);
  for (const item of t.content ?? []) {
    if (item.type === 'diff') {
      parent.append(el('strong', item.path || 'File change'));
      field(parent, 'Before', item.oldText ?? '', 'removed');
      field(parent, 'After', item.newText, 'added');
    } else field(parent, 'Result', item.content?.text ?? item);
  }
  field(parent, 'Output', t.rawOutput);
}

// Keep one detail page mounted, even for multi-megabyte tool results.
function detailPager(seq: number, load: Detail) {
  const box = el('div'),
    body = el('pre'),
    status = el('small', 'Preview truncated');
  let offset = 0,
    next: number | null = 0;
  const back = button('Previous part', () => void read(offsets.at(-1)!, true));
  const more = button('Open full data', () => void read(next!));
  const offsets: number[] = [];
  back.hidden = body.hidden = true;
  async function read(start: number, previous = false) {
    back.disabled = more.disabled = true;
    try {
      const page = await load(seq, start);
      if (previous) offset = offsets.pop()!;
      else {
        if (start) offsets.push(offset);
        offset = start;
      }
      next = page.next;
      body.textContent = page.text;
      status.textContent = 'Raw event · part ' + (offsets.length + 1);
      body.hidden = false;
      more.textContent = 'Next part';
      more.hidden = next === null;
      back.hidden = !offsets.length;
    } catch (e) {
      status.textContent = String(e);
    } finally {
      back.disabled = more.disabled = false;
    }
  }
  box.append(status, body, back, more);
  return box;
}

type Row = {
  first: number;
  last: number;
  turn: string;
  type: string;
  node: HTMLElement;
  text: string;
  tool?: Tool;
  key?: string;
  details: number[];
};
export class Transcript {
  private rows: Row[] = [];
  private tools = new Map<string, Row>();
  constructor(
    private root: HTMLElement,
    private agent: string,
    private load: Detail,
    private chatId?: string,
  ) {}
  get first() {
    return this.rows[0]?.first ?? 0;
  }
  private streaming: Row | undefined;
  private lastSeq = 0;
  get last() {
    return this.lastSeq;
  }
  clear() {
    this.streaming = undefined;
    this.rows = [];
    this.tools.clear();
    this.lastSeq = 0;
    this.root.replaceChildren();
  }
  append(events: EventRow[], streaming = false) {
    const dirty = new Set<Row>();
    for (const e of events) {
      if (e.seq <= this.lastSeq) continue;
      this.lastSeq = e.seq;
      // A terminal turn does not prove success or failure for unfinished tools.
      if (
        e.type === 'error' ||
        (e.type === 'status' &&
          ['end_turn', 'max_tokens', 'max_turn_requests', 'refusal', 'cancelled'].includes(
            e.text ?? '',
          ))
      ) {
        for (const prior of this.tools.values()) {
          if (
            prior.turn === e.turnId &&
            prior.tool &&
            !['completed', 'failed', 'cancelled'].includes(prior.tool.status ?? '')
          ) {
            prior.tool.status = 'No final status';
            dirty.add(prior);
          }
        }
      }
      const key =
        e.type === 'usage'
          ? JSON.stringify([e.turnId])
          : e.toolCall && e.type === 'tool'
            ? JSON.stringify([e.turnId, e.toolCall.toolCallId])
            : undefined;
      const tail = this.rows.at(-1);
      let row = key ? this.tools.get(key) : undefined;
      if (row && row.details.length >= 8) row = undefined;
      if (
        !row &&
        !e.truncated &&
        (e.type === 'assistant' || e.type === 'user') &&
        tail?.type === e.type &&
        tail.turn === e.turnId &&
        !tail.details.length &&
        tail.text.length + (e.text?.length ?? 0) <= 32768
      )
        row = tail;
      if (!row) {
        row = {
          first: e.seq,
          last: e.seq,
          turn: e.turnId,
          type: e.type,
          node: el('section', '', 'native ' + e.type),
          text: '',
          details: [],
        };
        this.rows.push(row);
        this.root.append(row.node);
        if (key) {
          row.key = key;
          this.tools.set(key, row);
        }
      }
      row.last = e.seq;
      if (e.truncated) row.details.push(e.seq);
      if (key && e.toolCall) row.tool = { ...row.tool, ...e.toolCall };
      if (e.type === 'assistant' || e.type === 'user') row.text += e.text ?? '';
      else if (e.type === 'permission')
        row.text = 'Permission requested · ' + (e.toolCall?.title ?? 'Tool');
      else if (e.type === 'resolved')
        row.text = 'Permission decision · ' + (e.optionId || 'Cancelled');
      else if (e.type === 'usage')
        row.text =
          'Usage · ' +
          Object.entries(e.usage ?? {})
            .map(([k, v]) => {
              if (k === 'cost' && v && typeof v === 'object' && 'amount' in v && 'currency' in v)
                return String(v.amount) + ' ' + String(v.currency);
              return k + ' ' + pretty(v);
            })
            .join(' · ');
      else if (e.type === 'plan')
        row.text =
          'Plan\n' +
          (Array.isArray(e.entries)
            ? e.entries
                .map(
                  (entry) =>
                    (entry.status || 'pending').replaceAll('_', ' ') + ' · ' + entry.content,
                )
                .join('\n')
            : e.text || '');
      else row.text = e.text === 'end_turn' ? 'Complete' : (e.text ?? e.type);
      dirty.add(row);
    }
    while (this.rows.length > 120) {
      const old = this.rows.shift()!;
      old.node.remove();
      if (old.key && this.tools.get(old.key) === old) this.tools.delete(old.key);
      dirty.delete(old);
    }
    const tail = this.rows.at(-1);
    const live = streaming && tail?.type === 'assistant' ? tail : undefined;
    if (this.streaming && this.streaming !== live && this.streaming.node.parentElement)
      dirty.add(this.streaming);
    this.streaming = live;
    for (const row of dirty) this.paint(row);
  }
  private paint(row: Row) {
    const n = row.node;
    n.dataset.seq = String(row.last);
    if (row.tool) {
      const tool = row.tool;
      let d = n.querySelector('details');
      if (!d) {
        d = el('details');
        d.append(el('summary'), el('div'));
        n.append(d);
      }
      d.querySelector('summary')!.title = tool.title || tool.kind || 'Tool';
      d.querySelector('summary')!.textContent =
        (tool.title || tool.kind || 'Tool') +
        ' · ' +
        (tool.status || 'Updated').replaceAll('_', ' ') +
        (row.details.length ? ' · Truncated' : '');
      const body = d.querySelector('div')!;
      const show = () => {
        body.replaceChildren();
        if (!d.open) return;
        if ((tool.title?.length ?? 0) > 60) field(body, 'Action', tool.title);
        toolBody(body, tool);
        for (const seq of row.details) body.append(detailPager(seq, this.load));
      };
      d.ontoggle = show;
      show();
      return;
    }
    if (row.type === 'voice' && this.chatId) {
      if (!n.hasChildNodes()) {
        const player = el('audio');
        player.controls = true;
        player.preload = 'none';
        player.setAttribute('aria-label', 'Your voice message');
        player.src = '/voice?' + new URLSearchParams({ id: this.chatId, seq: String(row.first) });
        n.append(el('small', 'You · ' + row.text), player);
      }
      return;
    }
    if (row.type === 'assistant') {
      const content = markdown(row.text, this.streaming === row);
      const old = n.querySelector<HTMLElement>('.markdown');
      if (old) morphdom(old, content, { onBeforeElUpdated: (a, b) => !a.isEqualNode?.(b) });
      else n.append(el('small', this.agent, 'speaker'), content);
    } else if (row.type === 'usage') {
      const d = n.querySelector('details') ?? el('details');
      d.replaceChildren(el('summary', 'Usage'), el('div', row.text.replace(/^Usage · /, '')));
      n.replaceChildren(d);
    } else {
      n.hidden = row.type === 'status' && row.text === 'Complete';
      n.textContent = row.text;
    }
    for (const seq of row.details) n.append(detailPager(seq, this.load));
  }
}
