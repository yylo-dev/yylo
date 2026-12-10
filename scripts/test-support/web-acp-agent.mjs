#!/usr/bin/env node
// Deterministic stdio peer. No credentials or network.
import { spawn } from 'node:child_process';
import { appendFileSync } from 'node:fs';
import { createInterface } from 'node:readline';
const agy = process.argv[2] === 'acp';
const sessionId = agy ? 'antigravity-test' : 'pi-test';
const send = (frame) => process.stdout.write(JSON.stringify({ jsonrpc: '2.0', ...frame }) + '\n');
const update = (update) => send({ method: 'session/update', params: { sessionId, update } });
const text = (text) =>
  update({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text } });
const configOptions = [
  {
    id: 'model',
    category: 'model',
    type: 'select',
    name: 'Model',
    currentValue: 'a',
    options: [
      { value: 'a', name: 'Alpha' },
      { value: 'b', name: 'Beta' },
    ],
  },
];
// Expose only a fixed capability for a synthetic test credential, never its value.
if (process.env.YY_TEST_PROJECT_KEY === 'fixture only') {
  configOptions[0].options.push({ value: 'project', name: 'Project model' });
}
let promptId;
const done = (stopReason = 'end_turn') => send({ id: promptId, result: { stopReason } });
for await (const line of createInterface({ input: process.stdin })) {
  const { id, method, params, result } = JSON.parse(line);
  if (process.env.YY_TEST_METHOD_LOG && method)
    appendFileSync(process.env.YY_TEST_METHOD_LOG, method + '\n');
  if (method === 'initialize' && process.env.YY_TEST_HOLD_INIT) continue;
  if (method === 'initialize')
    send({
      id,
      result: {
        protocolVersion: 1,
        agentCapabilities: agy
          ? {
              promptCapabilities: { audio: !process.env.YY_TEST_NO_AUDIO },
              sessionCapabilities: { resume: {} },
            }
          : { loadSession: true },
      },
    });
  else if (
    method === 'session/new' ||
    (method === (agy ? 'session/resume' : 'session/load') && params.sessionId === sessionId)
  ) {
    if (method === 'session/load') text('REPLAY MUST BE IGNORED');
    send({ id, result: { sessionId, configOptions } });
  } else if (method === 'session/set_config_option') {
    configOptions[0].currentValue = params.value;
    send({ id, result: { configOptions } });
  } else if (method === 'session/cancel') done('cancelled');
  else if (id === 'permission') {
    text('Decision ' + (result.outcome.optionId || result.outcome.outcome));
    done();
  } else if (method === 'session/prompt' && params.sessionId === sessionId) {
    promptId = id;
    const audio = params.prompt.find((p) => p.type === 'audio');
    if (audio) {
      const caption = params.prompt.find((p) => p.type === 'text')?.text || 'voice only';
      text(
        'Received ' +
          audio.mimeType +
          ' ' +
          Buffer.from(audio.data, 'base64').length +
          ' bytes · ' +
          caption,
      );
      done();
      continue;
    }
    const prompt = params.prompt[0].text;
    if (prompt === 'child') {
      const child = spawn(
        process.execPath,
        ['-e', "process.on('SIGTERM',()=>{});console.log('ready');setTimeout(()=>{},15000)"],
        { stdio: ['ignore', 'pipe', 'ignore'] },
      );
      await new Promise((resolve) => child.stdout.once('data', resolve));
      text(process.pid + ',' + child.pid);
      done();
      continue;
    }
    if (prompt === 'benchmark-clock') {
      for (let i = 0; i < 35; i++) {
        text('**tick' + i + 'x' + Date.now() + '** ');
        await new Promise((resolve) => setTimeout(resolve, 90));
      }
      done();
      continue;
    }
    if (prompt.startsWith('benchmark-history-')) {
      text('Answer ' + prompt);
      done();
      continue;
    }
    if (prompt === 'Summarize the project layout') {
      const root = 'file:///Users/developer/Projects/yylo/packages/cli/src';
      for (const part of [
        '## Project layout\n\nThe CLI keeps the **session runtime** separate from the web interface.\n\n',
        '- [commands](' + root + '/commands) handles requests.\n',
        '- [sessions](' + root + '/sessions) stores conversation history.\n',
        '- [web](' + root + '/web) renders agent updates.\n\n',
        'Start the local app with this command.\n\n```bash\nyy web serve\n```',
      ]) {
        text(part);
        await new Promise((resolve) => setTimeout(resolve, 80));
      }
      update({
        sessionUpdate: 'usage_update',
        used: 75,
        size: 4096,
        cost: { amount: 0.02, currency: 'USD' },
      });
      done();
      continue;
    }
    if (prompt === 'crash') {
      console.error('PRIVATE DIAGNOSTIC');
      process.exit(7);
    }
    if (prompt === 'malformed') process.stdout.write('broken json\n');
    update({
      sessionUpdate: 'agent_thought_chunk',
      content: { type: 'text', text: 'PRIVATE REASONING' },
    });
    const toolCall = {
      toolCallId: 'edit-1',
      title: 'Edit greeting',
      kind: 'edit',
      status: 'in_progress',
      rawInput: { path: 'hello.ts' },
    };
    update({ sessionUpdate: 'tool_call', ...toolCall });
    if (prompt === 'permission') {
      send({
        id: 'permission',
        method: 'session/request_permission',
        params: {
          sessionId,
          toolCall,
          options: [
            { optionId: 'yes', kind: 'allow_once', name: 'Allow once' },
            { optionId: 'no', kind: 'reject_once', name: 'Deny once' },
            { optionId: 'always', kind: 'allow_always', name: 'Always allow' },
          ],
        },
      });
      continue;
    }
    update({
      sessionUpdate: 'tool_call_update',
      toolCallId: 'edit-1',
      status: 'completed',
      content: [{ type: 'diff', path: 'hello.ts', oldText: 'hello', newText: 'hello world' }],
      rawOutput: prompt === 'large' ? 'x'.repeat(10 * 1024 * 1024) : 'OK',
    });
    if (prompt === 'slow') {
      text('Waiting for cancellation');
      continue;
    }
    const frame = JSON.stringify({
      jsonrpc: '2.0',
      method: 'session/update',
      params: {
        sessionId,
        update: {
          sessionUpdate: 'agent_message_chunk',
          content: { type: 'text', text: '**' + sessionId + '** ' + prompt + '\n' },
        },
      },
    });
    process.stdout.write(frame.slice(0, 20));
    process.stdout.write(frame.slice(20) + '\n');
    text('\n```ts\nconst greeting = "hello";\n```');
    update({
      sessionUpdate: 'usage_update',
      used: 75,
      size: 4096,
      cost: { amount: 0.02, currency: 'USD' },
    });
    done();
  } else if (method && id != null) send({ id, error: { code: -32601, message: 'unsupported' } });
}
