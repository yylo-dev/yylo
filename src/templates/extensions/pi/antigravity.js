// Pi resolves this compatibility import on both sides of its package rename.
import { createAssistantMessageEventStream } from '@mariozechner/pi-ai';
import { Antigravity } from '../../services/antigravity-acp.mjs';

const provider = 'yylo-antigravity';
const entryType = 'yylo-antigravity-session';
const cost = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 };

export default function antigravity(pi) {
  let ctx, client, session, input;
  pi.on('session_start', (_event, context) => {
    ctx = context;
    session =
      process.env.YYLO_ANTIGRAVITY_SESSION ||
      ctx.sessionManager
        .getBranch()
        .findLast((entry) => entry.type === 'custom' && entry.customType === entryType)?.data
        ?.sessionId;
  });
  pi.on('session_shutdown', () => {
    client?.close();
    client = input = undefined;
  });
  // Consume each fresh input once. Never serialize Pi's transcript, tools, system
  // instructions, compaction summaries or automatic retries into an ACP prompt.
  pi.on('input', (event) => {
    input =
      event.source === 'extension'
        ? undefined
        : [
            ...(event.text ? [{ type: 'text', text: event.text }] : []),
            ...(event.images || []).map(({ data, mimeType }) => ({
              type: 'image',
              data,
              mimeType,
            })),
          ];
    return { action: 'continue' };
  });

  function connect() {
    return new Antigravity({
      cwd: ctx.cwd,
      session,
      model: process.env.YYLO_ANTIGRAVITY_MODEL,
      sessionFile: process.env.YYLO_ANTIGRAVITY_SESSION_FILE,
      onSession(sessionId) {
        if (sessionId !== session || process.env.YYLO_ANTIGRAVITY_SESSION) {
          pi.appendEntry(entryType, { sessionId });
        }
        session = sessionId;
      },
      diagnostic(message) {
        if (ctx.hasUI)
          ctx.ui.setStatus(provider, message.replace(/[\x00-\x1f\x7f]/g, ' ').slice(0, 180));
      },
      async permission({ toolCall, options }, signal) {
        const once = options.find((o) => o.kind === 'allow_once');
        if (!ctx.hasUI || !once) return;
        const detail = JSON.stringify(toolCall.rawInput ?? toolCall.locations ?? {}, null, 2);
        const title = String(toolCall.title || toolCall.toolCallId).replace(
          /[\x00-\x1f\x7f]/g,
          ' ',
        );
        if (await ctx.ui.confirm('Allow once? ' + title, detail, { signal })) return once.optionId;
      },
    });
  }

  pi.registerProvider(provider, {
    baseUrl: 'acp://antigravity',
    apiKey: 'local-acp',
    api: provider,
    models: [
      {
        id: 'auto',
        name: 'Antigravity',
        reasoning: false,
        input: ['text', 'image'],
        cost,
        contextWindow: 1000000,
        maxTokens: 65536,
      },
    ],
    streamSimple(model, _context, options = {}) {
      const stream = createAssistantMessageEventStream();
      const prompt = input;
      input = undefined;
      const block = { type: 'text', text: '' };
      const message = {
        role: 'assistant',
        provider,
        api: model.api,
        model: model.id,
        timestamp: Date.now(),
        content: [block],
        stopReason: 'pending',
        usage: { ...cost, totalTokens: 0, cost: { ...cost, total: 0 } },
      };
      void (async () => {
        try {
          if (!prompt?.length) throw new Error('Enter a fresh prompt for Antigravity.');
          if (!client || client.closed) client = connect();
          stream.push({ type: 'start', partial: message });
          stream.push({ type: 'text_start', contentIndex: 0, partial: message });
          await client.prompt(
            prompt,
            (delta) => {
              block.text += delta;
              stream.push({ type: 'text_delta', contentIndex: 0, delta, partial: message });
            },
            options.signal,
          );
          stream.push({ type: 'text_end', contentIndex: 0, content: block.text, partial: message });
          message.stopReason = 'stop';
          stream.push({ type: 'done', reason: 'stop', message });
        } catch (e) {
          message.stopReason = options.signal?.aborted ? 'aborted' : 'error';
          message.errorMessage = e.message;
          stream.push({ type: 'error', reason: message.stopReason, error: message });
        } finally {
          stream.end();
        }
      })();
      return stream;
    },
  });
}
