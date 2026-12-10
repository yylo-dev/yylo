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
  preparing?: boolean;
  sleeping?: boolean;
  canResume?: boolean;
  offline: boolean;
  permissions: Permission[];
  models: { id: string; name: string }[];
  model?: string;
};
type Api = <T>(op: string, data: Record<string, unknown>, signal?: AbortSignal) => Promise<T>;
const byId = (id: string) => document.getElementById(id)!;
export { recorder } from './web-recorder.js';
export function connect(
  id: string,
  agent: string,
  api: Api,
  update: (
    busy: boolean,
    status: string,
    offline: boolean,
    preparing: boolean,
    sleeping?: boolean,
  ) => void,
) {
  const lifetime = new AbortController(),
    signal = lifetime.signal;
  const request = <T>(op: string, data: Record<string, unknown>) =>
    api<T>(op, { id, ...data }, signal);
  const feed = byId('feed'),
    permissions = byId('permissions'),
    model = byId('nativeModel') as HTMLSelectElement;
  const log = new Transcript(
    byId('messages'),
    agent,
    (seq, offset) => request('detail', { seq, offset }),
    id,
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
  const preference = 'yy.model.' + id;
  model.onchange = () => {
    sessionStorage.setItem(preference, model.value);
    model.title = model.options[model.selectedIndex]?.textContent || 'Next model';
  };
  function controls(p: Page) {
    const welcome = byId('connection');
    welcome.hidden = !!log.last;
    if (!welcome.hidden) {
      const heading = p.preparing
        ? 'Connecting to ' + agent + '…'
        : p.offline
          ? p.sleeping
            ? 'Agent sleeping'
            : 'Session saved'
          : 'Ready to chat';
      const hint = p.preparing
        ? 'Waiting for the agent to report its models.'
        : p.offline
          ? p.sleeping
            ? p.canResume
              ? 'Send a message to resume this session.'
              : 'This agent does not advertise session restore.'
            : 'Reconnect to see available models.'
          : p.models.length
            ? 'Choose a model below or send with the current one.'
            : 'This agent uses its configured model.';
      welcome.replaceChildren(el('h2', heading), el('p', hint, 'muted'));
    }
    active = p.busy;
    offline = p.offline;
    update(
      active,
      p.preparing
        ? 'Connecting…'
        : p.permissions.length
          ? 'Approval needed'
          : offline
            ? p.sleeping
              ? p.canResume
                ? 'Sleeping · send to resume'
                : 'Sleeping · restore unavailable'
              : 'Saved · send to try resume'
            : active
              ? 'Working…'
              : 'Ready',
      offline,
      !!p.preparing,
      !!p.sleeping,
    );
    const choices = JSON.stringify([p.models, p.model, p.offline, p.preparing, p.sleeping]);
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
      const pending = sessionStorage.getItem(preference);
      const desired = p.models.some((m) => m.id === pending) ? pending : p.model;
      model.value = p.models.some((m) => m.id === desired) ? desired! : '';
      model.title = p.models.length
        ? 'Next model · ' + model.options[model.selectedIndex]?.textContent
        : 'This agent did not offer model choices';
      model.parentElement!.hidden = (p.offline && !p.sleeping) || !!p.preparing;
    }
    model.disabled = active || !p.models.length;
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
      const context = el('details');
      context.append(el('summary', 'Review request'));
      toolBody(context, decision.toolCall);
      context.open = true;
      card.append(context);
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
          log.append(p.events, p.busy && !p.more);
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
        update(active, 'Reconnecting…', offline, false);
        await new Promise((resolve) => setTimeout(resolve, 1000));
      }
    }
  }
  void follow();
  return () => {
    lifetime.abort();
    byId('messages')
      .querySelectorAll('audio')
      .forEach((player) => player.pause());
    byId('connection').hidden = true;
    permissions.replaceChildren();
    model.onchange = null;
    model.replaceChildren();
    model.parentElement!.hidden = older.hidden = newer.hidden = latest.hidden = true;
    older.disabled = newer.disabled = false;
    older.onclick = newer.onclick = latest.onclick = null;
  };
}

export function relativeTime(ms: number, now = Date.now()) {
  const age = Math.max(0, now - ms);
  if (age < 60000) return 'just now';
  if (age < 3600000) return Math.floor(age / 60000) + 'min ago';
  if (age < 86400000) return Math.floor(age / 3600000) + 'h ago';
  if (age < 7 * 86400000) return Math.floor(age / 86400000) + 'd ago';
  return new Date(ms).toLocaleDateString(undefined, {
    year: 'numeric',
    month: 'short',
    day: 'numeric',
  });
}
