// @vitest-environment happy-dom
import { describe, it, expect, vi } from 'vitest';
import { Transcript, type EventRow } from '../web-native-render.js';
import { connect, relativeTime } from '../web-native.js';
import { page } from '../web-page.js';

const msg = (seq: number, text: string, type = 'assistant'): EventRow => ({
  seq,
  text,
  type,
  turnId: 't',
});
function view() {
  const root = document.createElement('div');
  const load = vi.fn(async (_seq: number, offset: number) => ({
    text: 'raw ' + offset,
    next: offset ? null : 9,
  }));
  return { root, load, log: new Transcript(root, 'pi', load) };
}
describe('native web rendering', () => {
  it('coalesces streaming content, ignores replay and preserves completed nodes', () => {
    const { root, log } = view();
    log.append([msg(1, 'question', 'user'), msg(2, '**hel')]);
    const question = root.firstChild;
    log.append([msg(2, 'duplicate'), msg(3, 'lo**\n\n```ts\nconst n=1\n```')]);
    expect(root.firstChild).toBe(question);
    expect(root.children).toHaveLength(2);
    expect(root.querySelector('strong')?.textContent).toBe('hello');
    expect(root.querySelector('.hljs-keyword')?.textContent).toBe('const');
    expect(root.lastElementChild?.getAttribute('data-seq')).toBe('3');
  });
  it('shows inert file labels, decodes paths as text and preserves unchanged streaming blocks', () => {
    const { root, log } = view();
    log.append([msg(1, '[folder](file:///Users/me/a%20b/%3Cimg%3E)\n\n**par')], true);
    expect(root.querySelector('a,img')).toBeNull();
    const file = root.querySelector<HTMLButtonElement>('.file-ref')!;
    expect(file.textContent).toBe('folder');
    expect(file.dataset.path).toBe('/Users/me/a b/<img>');
    expect(root.querySelector('strong')?.textContent).toBe('par');
    log.append([msg(2, 'tial')], true);
    expect(root.querySelector('.file-ref')).toBe(file);
    expect(root.querySelector('strong')?.textContent).toBe('partial');
    log.append([msg(3, 'end_turn', 'status')]);
    expect(root.querySelector('strong')).toBeNull();
    expect(root.textContent).toContain('**partial');
  });
  it('rejects executable markup, automatic image loads, unsafe links and code fence injection', () => {
    const { root, log } = view();
    log.append([
      msg(
        1,
        '<img src=x onerror=alert(1)> <script>bad()</script> ![x](https://example.com/x) [bad](javascript:alert(1)) [local](/api) [good](https://example.org)\n\n```ts\n</code><img src=x>\n```',
      ),
    ]);
    expect(root.querySelector('img,script,iframe')).toBeNull();
    expect(Array.from(root.querySelectorAll('a'), (a) => a.getAttribute('href'))).toEqual([
      'https://example.com/x',
      'https://example.org',
    ]);
    expect(root.querySelector('a')?.rel).toContain('noopener');
  });
  it('merges partial tools per turn and lazily pages truncated data', async () => {
    const { root, load, log } = view();
    const tool = { toolCallId: '1', title: 'Edit', rawInput: { path: 'file' } };
    log.append([
      { ...msg(1, '', 'tool'), toolCall: tool },
      {
        ...msg(2, '', 'tool'),
        truncated: true,
        toolCall: {
          toolCallId: '1',
          status: 'completed',
          content: [{ type: 'diff', path: 'file', oldText: 'old', newText: '<img>' }],
        },
      },
    ]);
    expect(root.children).toHaveLength(1);
    const details = root.querySelector('details')!;
    expect(details.textContent).toContain('Edit · completed');
    expect(load).not.toHaveBeenCalled();
    details.open = true;
    details.ontoggle!(new Event('toggle') as ToggleEvent);
    expect(details.textContent).toContain('path');
    expect(details.querySelector('.added')?.textContent).toBe('<img>');
    expect(details.querySelector('img')).toBeNull();
    const next = details.querySelectorAll('button')[1]!;
    next.click();
    await vi.waitFor(() => expect(details.textContent).toContain('raw 0'));
    next.click();
    await vi.waitFor(() => expect(details.textContent).toContain('raw 9'));
    expect(details.textContent).not.toContain('raw 0');
    details.querySelector('button')!.click();
    await vi.waitFor(() => expect(details.textContent).toContain('raw 0'));
    log.append([{ ...msg(3, '', 'tool'), turnId: 'other', toolCall: tool }]);
    expect(root.children).toHaveLength(2);
  });
  it('does not claim unfinished tools are still running after a terminal turn', () => {
    const { root, log } = view();
    log.append([
      { ...msg(1, '', 'tool'), toolCall: { toolCallId: 'tool', status: 'in_progress' } },
    ]);
    expect(root.textContent).toContain('in progress');
    log.append([msg(2, 'cancelled', 'status')]);
    expect(root.textContent).toContain('No final status');
    expect(root.textContent).not.toContain('in progress');
  });
  it('bounds the mounted transcript across ten thousand messages', () => {
    const { root, log } = view();
    for (let i = 0; i < 10000; i += 100)
      log.append(
        Array.from({ length: 100 }, (_, j) => ({
          ...msg(i + j + 1, 'hello', 'user'),
          turnId: String(i + j),
        })),
      );
    expect(root.children.length).toBeLessThanOrEqual(120);
    expect(log.last).toBe(10000);
    expect(log.first).toBeGreaterThan(1);
  });
  it('restores authoritative approvals and model choices and aborts on chat switch', async () => {
    document.body.innerHTML = page.split('<body>')[1]!.split('<script')[0]!;
    document.getElementById('app')!.hidden = false;
    const api = vi.fn(async (op: string, data: Record<string, unknown>) => {
      if (op === 'permission') return {};
      if (data.after !== undefined) return new Promise(() => {});
      return {
        events: [msg(8, 'latest')],
        more: true,
        busy: true,
        offline: false,
        permissions: [
          {
            requestId: 'r',
            toolCall: { title: 'Read', rawInput: { path: 'file' } },
            options: [{ optionId: 'no', kind: 'reject_once', name: 'Deny once' }],
          },
        ],
        models: [{ id: 'm', name: 'Model' }],
        model: 'm',
      };
    });
    const stop = connect('chat', 'pi', api as never, vi.fn());
    await vi.waitFor(() =>
      expect(document.getElementById('permissions')!.textContent).toContain('Read'),
    );
    expect(document.getElementById('older')!.hidden).toBe(false);
    expect((document.getElementById('nativeModel') as HTMLSelectElement).value).toBe('m');
    document.querySelectorAll<HTMLButtonElement>('#permissions button')[1]!.click();
    expect(api).toHaveBeenCalledWith(
      'permission',
      { id: 'chat', requestId: 'r', optionId: 'no' },
      expect.anything(),
    );
    expect(api).toHaveBeenCalledWith(
      'events',
      expect.objectContaining({ id: 'chat', after: 8, wait: true }),
      expect.anything(),
    );
    stop();
    expect(document.getElementById('permissions')!.textContent).toBe('');
    expect((api.mock.calls[0] as unknown as [string, unknown, AbortSignal])[2].aborted).toBe(true);
  });
});

it('uses elapsed time until exactly seven days', () => {
  const t = Date.UTC(2020, 5, 3, 12);
  for (const [age, label] of [
    [-1, 'just now'],
    [10 * 60000, '10min ago'],
    [3600000, '1h ago'],
    [2 * 86400000, '2d ago'],
    [7 * 86400000 - 1, '6d ago'],
  ] as const)
    expect(relativeTime(t, t + age)).toBe(label);
  expect(relativeTime(t, t + 7 * 86400000)).toContain('2020');
});
