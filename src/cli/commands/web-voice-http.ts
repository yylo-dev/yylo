import type { IncomingMessage, ServerResponse } from 'node:http';
import { maxVoiceSeconds, maxVoiceBytes, type Voice } from './web-voice.js';

const maxBody = maxVoiceBytes + 160000;
export async function readVoice(req: IncomingMessage) {
  // Bound chunked requests too, before invoking the platform multipart parser.
  const data: Buffer[] = [];
  let total = 0;
  if (Number(req.headers['content-length']) > maxBody) throw Error('Voice request too large');
  const stream = req.iterator({ destroyOnReturn: false });
  try {
    while (true) {
      const part = await stream.next();
      if (part.done) break;
      const chunk: Buffer = part.value;
      total += chunk.length;
      if (total > maxBody) throw Error('Voice request too large');
      data.push(chunk);
    }
  } finally {
    await stream.return?.();
  }
  const form = await new Response(Buffer.concat(data), {
    headers: { 'Content-Type': req.headers['content-type']! },
  })
    .formData()
    .catch(() => {
      throw Error('Invalid voice upload');
    });
  const meta = form.get('message'),
    file = form.get('audio');
  if (
    form.getAll('audio').length !== 1 ||
    form.getAll('message').length !== 1 ||
    typeof meta !== 'string' ||
    meta.length > 150000 ||
    !file ||
    typeof file === 'string' ||
    !file.size ||
    file.size > maxVoiceBytes
  )
    throw Error('Expected one voice recording up to 2 MiB');
  const seconds = Number(form.get('seconds'));
  if (!Number.isInteger(seconds) || seconds < 1 || seconds > maxVoiceSeconds)
    throw Error('Record up to one minute');
  let message;
  try {
    message = JSON.parse(meta);
  } catch {
    throw Error('Invalid voice message');
  }
  const mimeType = file.type.split(';')[0];
  const bytes = Buffer.from(await file.arrayBuffer());
  // Check browser container signatures. This is not a full media decoder.
  const header = bytes.subarray(0, 65536);
  const webm =
    mimeType === 'audio/webm' &&
    header.length >= 4 &&
    header.readUInt32BE(0) === 0x1a45dfa3 &&
    header.includes('webm') &&
    header.includes('A_OPUS') &&
    !header.includes('V_VP');
  const mp4 =
    mimeType === 'audio/mp4' &&
    header.toString('ascii', 4, 8) === 'ftyp' &&
    header.includes('soun') &&
    !header.includes('vide');
  if (!webm && !mp4) throw Error('Expected WebM/Opus or MP4 audio');
  return { message, voice: { mimeType, bytes, seconds } satisfies Voice & { seconds: number } };
}

// Safari probes the first bytes and requests the remainder when playback starts.
export function playVoice(res: ServerResponse, voice: Voice, range?: string) {
  const n = voice.bytes.length;
  res.setHeader('Content-Type', voice.mimeType);
  res.setHeader('X-Content-Type-Options', 'nosniff');
  res.setHeader('Cross-Origin-Resource-Policy', 'same-origin');
  res.setHeader('Accept-Ranges', 'bytes');
  if (!range) {
    res.end(voice.bytes);
    return;
  }
  const match = /^bytes=(\d*)-(\d*)$/.exec(range);
  const start = match?.[1] ? Number(match[1]) : Math.max(0, n - Number(match?.[2]));
  const end = match?.[1] && match[2] ? Math.min(n - 1, Number(match[2])) : n - 1;
  if (!Number.isSafeInteger(start) || start > end) {
    res.writeHead(416, { 'Content-Range': 'bytes */' + n });
    res.end();
    return;
  }
  res.writeHead(206, {
    'Content-Range': 'bytes ' + start + '-' + end + '/' + n,
    'Content-Length': end - start + 1,
  });
  res.end(voice.bytes.subarray(start, end + 1));
}
