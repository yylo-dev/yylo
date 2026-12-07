import {
  Transcript,
  el,
  button,
  toolBody,
  type EventRow,
  type Permission,
} from './web-native-render.js';

type Page = {
  events: EventRow[];
  more: boolean;
  busy: boolean;
  offline: boolean;
  permissions: Permission[];
  models: { id: string; name: string }[];
  model?: string;
};
type Api = <T>(op: string, data: Record<string, unknown>, signal?: AbortSignal) => Promise<T>;
const byId = (id: string) => document.getElementById(id)!;
export function connect(
  id: string,
  agent: string,
  api: Api,
  update: (busy: boolean, status: string, offline: boolean) => void,
) {
  const lifetime = new AbortController(),
    signal = lifetime.signal;
  const request = <T>(op: string, data: Record<string, unknown>) =>
    api<T>(op, { id, ...data }, signal);
  const feed = byId('feed'),
    permissions = byId('permissions'),
    model = byId('nativeModel') as HTMLSelectElement;
  const log = new Transcript(byId('messages'), agent, (seq, offset) =>
    request('detail', { seq, offset }),
  );
  const older = byId('older') as HTMLButtonElement,
    newer = byId('newer') as HTMLButtonElement,
    latest = byId('latest');
  let cursor: number | undefined,
    history = false,
    generation = 0,
    decisionKey = '',
    modelKey = '',
    stopped = false;
  let active = false,
    offline = false;
  const error = (e: unknown) => {
    if (!signal.aborted) byId('notice').textContent = String(e);
  };
  function controls(p: Page) {
    active = p.busy;
    offline = p.offline;
    update(
      active,
      p.permissions.length
        ? 'Approval needed'
        : offline
          ? 'Saved · send to try resume'
          : active
            ? 'Working…'
            : 'Ready',
      offline,
    );
    const choices = JSON.stringify([p.models, p.model]);
    if (choices !== modelKey) {
      modelKey = choices;
      const options = p.models.map((m) => {
        const o = el('option', m.name);
        o.value = m.id;
        return o;
      });
      if (!p.models.some((m) => m.id === p.model)) {
        const current = el('option', p.model || 'Current model');
        current.value = '';
        options.unshift(current);
      }
      model.replaceChildren(...options);
      model.value = p.models.some((m) => m.id === p.model) ? p.model! : '';

      model.parentElement!.hidden = !p.models.length;
    }
    model.disabled = active;
    const key = JSON.stringify(p.permissions);
    if (key === decisionKey) return;
    decisionKey = key;
    permissions.replaceChildren();
    for (const decision of p.permissions) {
      const card = el('div', '', 'approval');
      card.append(
        el('strong', 'Permission requested'),
        el('p', decision.toolCall.title || 'Tool request'),
      );
      toolBody(card, decision.toolCall);
      async function answer(optionId: string) {
        const buttons = card.querySelectorAll('button');
        buttons.forEach((b) => (b.disabled = true));
        try {
          await request('permission', { requestId: decision.requestId, optionId });
        } catch (e) {
          error(e);
          buttons.forEach((b) => (b.disabled = false));
        }
      }
      const cancel = button('Cancel request', () => void answer(''));
      card.append(cancel);
      for (const option of decision.options) {
        // The permission kind is authoritative even if an agent supplies a misleading label.
        const action = option.kind === 'allow_once' ? 'Allow once' : 'Deny once';
        card.append(
          button(
            option.name === action ? action : action + ' · ' + option.name,
            () => void answer(option.optionId),
          ),
        );
      }
      permissions.append(card);
    }
  }
  function nav() {
    older.hidden = log.first <= 1;
    newer.hidden = !history || log.last >= (cursor ?? 0);
    latest.hidden = !history;
  }
  async function page(direction: 'older' | 'newer' | 'latest') {
    const version = ++generation;
    history = true;
    older.disabled = newer.disabled = true;
    try {
      const p = await request<Page>(
        'events',
        direction === 'older'
          ? { before: log.first }
          : direction === 'newer'
            ? { after: log.last }
            : {},
      );
      if (signal.aborted || version !== generation) return;
      if (p.events.length || direction === 'latest') {
        log.clear();
        log.append(p.events);
      }
      // Stay on the selected page when the tail has advanced during this read.
      history = direction !== 'latest' || log.last < (cursor ?? 0);
      feed.scrollTop = direction === 'newer' ? 0 : feed.scrollHeight;
    } catch (e) {
      error(e);
    } finally {
      if (!signal.aborted && version === generation) {
        older.disabled = newer.disabled = false;
        nav();
      }
    }
  }
  older.onclick = () => void page('older');
  newer.onclick = () => void page('newer');
  latest.onclick = () => void page('latest');

  async function follow() {
    while (!signal.aborted && !stopped) {
      try {
        const p: Page = await request(
          'events',
          cursor === undefined
            ? {}
            : { after: cursor, wait: true, seen: history || document.hidden ? 'no' : 'yes' },
        );
        if (signal.aborted) return;
        if (p.events.length && cursor !== undefined && p.events[0]!.seq > cursor + 1) {
          // Recover a missing range from the newest persisted page.
          cursor = undefined;
          history = false;
          generation++;
          log.clear();
          continue;
        }
        // Coalesce each replay page into one paint. Hidden tabs cannot rely on animation frames.
        if (p.events.length && !document.hidden)
          await new Promise<void>((resolve) => requestAnimationFrame(() => resolve()));
        if (signal.aborted) return;
        const near = feed.scrollHeight - feed.scrollTop - feed.clientHeight < 90;
        if (cursor !== undefined && !near && p.events.length) history = true;
        if (!history) {
          log.append(p.events);
          if (p.events.length || cursor === undefined) feed.scrollTop = feed.scrollHeight;
        }
        cursor = p.events.at(-1)?.seq ?? cursor ?? 0;
        controls(p);
        nav();
      } catch (e) {
        if (signal.aborted) return;
        if (byId('app').hidden) {
          stopped = true;
          return;
        }
        update(active, 'Reconnecting…', offline);
        await new Promise((resolve) => setTimeout(resolve, 1000));
      }
    }
  }
  void follow();
  return () => {
    lifetime.abort();
    permissions.replaceChildren();
    model.replaceChildren();
    model.parentElement!.hidden = older.hidden = newer.hidden = latest.hidden = true;
    older.disabled = newer.disabled = false;
    older.onclick = newer.onclick = latest.onclick = null;
  };
}
