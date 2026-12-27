// Pi resolves this compatibility import on both sides of its package rename.
import { writeFileSync } from 'node:fs';
import { createAssistantMessageEventStream } from '@mariozechner/pi-ai';
import { Antigravity } from './antigravity-acp.mjs';

const provider = 'yylo-antigravity';
const entryType = 'yylo-antigravity-session';
const cost = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 };

function sliceSafeUtf16(str, maxUnits) {
  if (str.length <= maxUnits) return str;
  let end = maxUnits;
  if (end > 0) {
    const code = str.charCodeAt(end - 1);
    // Avoid splitting a UTF-16 surrogate pair (high surrogate U+D800..U+DBFF without low surrogate).
    if (code >= 0xd800 && code <= 0xdbff) end -= 1;
  }
  return str.slice(0, end);
}

function parseDelayMs(rawValue, fallback) {
  if (rawValue === undefined || rawValue === '') return fallback;
  const parsed = Number(rawValue);
  return Number.isFinite(parsed) && parsed >= 0 ? parsed : fallback;
}

function extractTextFromMessages(messages) {
  if (!Array.isArray(messages)) return '';
  for (let i = messages.length - 1; i >= 0; i -= 1) {
    const msg = messages[i];
    if (!msg || msg.role !== 'assistant') continue;
    if (typeof msg.content === 'string') return msg.content;
    if (Array.isArray(msg.content)) {
      const text = msg.content
        .filter((part) => part && part.type === 'text' && typeof part.text === 'string')
        .map((part) => part.text)
        .join('');
      if (text) return text;
    }
    if (typeof msg.errorMessage === 'string' && msg.errorMessage) return msg.errorMessage;
  }
  return '';
}

function extractLatestAssistantStopReason(messages) {
  if (!Array.isArray(messages)) return undefined;
  for (let i = messages.length - 1; i >= 0; i -= 1) {
    const msg = messages[i];
    if (!msg || msg.role !== 'assistant') continue;
    return typeof msg.stopReason === 'string' && msg.stopReason ? msg.stopReason : undefined;
  }
  return undefined;
}

function writeCapturePayload(capturePath, payload) {
  if (!capturePath) return;
  try {
    writeFileSync(capturePath, JSON.stringify(payload), { encoding: 'utf8', mode: 0o600 });
  } catch {
    // Keep shutdown and interactive behavior even if capture writing fails.
  }
}

export default function antigravity(pi) {
  let ctx, client, session, input;
  let completed = false;
  let pendingShutdownTimer;

  const isAutoExitEnabled = () =>
    /^(1|true)$/i.test((process.env.YYLO_ANTIGRAVITY_AUTO_EXIT || '').trim());
  const getCapturePath = () => (process.env.YYLO_ANTIGRAVITY_CAPTURE_FILE || '').trim();

  function clearPendingShutdown() {
    if (pendingShutdownTimer !== undefined) {
      clearTimeout(pendingShutdownTimer);
      pendingShutdownTimer = undefined;
    }
  }

  function buildCapturePayload(event) {
    const messages = Array.isArray(event?.messages) ? event.messages : [];
    const stopReason = extractLatestAssistantStopReason(messages);
    const resultText = extractTextFromMessages(messages);
    const isError = stopReason === 'error';
    const resolvedResult = isError ? resultText || 'Request error' : resultText;
    const resolvedSessionId =
      (typeof session === 'string' && session.trim() ? session.trim() : undefined) ||
      (typeof process.env.YYLO_ANTIGRAVITY_SESSION === 'string' &&
      process.env.YYLO_ANTIGRAVITY_SESSION.trim()
        ? process.env.YYLO_ANTIGRAVITY_SESSION.trim()
        : undefined);
    const payload = {
      type: 'result',
      subtype: isError ? 'error' : 'success',
      is_error: isError,
      result: resolvedResult,
      sub_agent_response: event,
    };
    if (isError) payload.error = resolvedResult;
    if (resolvedSessionId) payload.session_id = resolvedSessionId;
    return payload;
  }

  async function finalizeAndShutdown(event, context) {
    try {
      const capturePath = getCapturePath();
      if (capturePath) writeCapturePayload(capturePath, buildCapturePayload(event));
    } finally {
      await context?.shutdown?.();
    }
  }

  pi.on('session_start', (event, context) => {
    ctx = context;
    const isInitialStartup = !event?.reason || event.reason === 'startup';
    session =
      (isInitialStartup ? process.env.YYLO_ANTIGRAVITY_SESSION : undefined) ||
      ctx.sessionManager
        .getBranch()
        .findLast((entry) => entry.type === 'custom' && entry.customType === entryType)?.data
        ?.sessionId;
    const capturePath = getCapturePath();
    if (capturePath && typeof session === 'string' && session.trim()) {
      writeCapturePayload(capturePath, {
        type: 'result',
        subtype: 'session',
        is_error: false,
        session_id: session.trim(),
      });
    }
  });
  pi.on('session_shutdown', () => {
    clearPendingShutdown();
    client?.close();
    client = input = undefined;
  });
  pi.on('agent_start', () => {
    clearPendingShutdown();
  });
  pi.on('agent_end', (event, context) => {
    const messages = Array.isArray(event?.messages) ? event.messages : [];
    const stopReason = extractLatestAssistantStopReason(messages);
    const capturePath = getCapturePath();

    if (!isAutoExitEnabled()) {
      if (capturePath && stopReason !== 'aborted') {
        writeCapturePayload(capturePath, buildCapturePayload(event));
      }
      return;
    }

    if (completed || stopReason === 'aborted') return;

    clearPendingShutdown();
    const defaultDelayMs = parseDelayMs(
      process.env.YYLO_ANTIGRAVITY_SHUTDOWN_DELAY_MS ?? process.env.PI_LIVE_SHUTDOWN_DELAY_MS,
      250,
    );
    const delayMs =
      stopReason === 'error'
        ? parseDelayMs(process.env.YYLO_ANTIGRAVITY_ERROR_SHUTDOWN_DELAY_MS, defaultDelayMs)
        : defaultDelayMs;

    pendingShutdownTimer = setTimeout(() => {
      pendingShutdownTimer = undefined;
      if (completed) return;
      completed = true;
      void finalizeAndShutdown(event, context || ctx);
    }, delayMs);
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
        const capturePath = getCapturePath();
        if (capturePath && typeof sessionId === 'string' && sessionId.trim()) {
          writeCapturePayload(capturePath, {
            type: 'result',
            subtype: 'session',
            is_error: false,
            session_id: sessionId.trim(),
          });
        }
      },
      diagnostic(message) {
        if (ctx.hasUI)
          ctx.ui.setStatus(provider, sliceSafeUtf16(message.replace(/[\x00-\x1f\x7f]/g, ' '), 180));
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
