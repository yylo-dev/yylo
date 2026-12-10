import { maxVoiceBytes, maxVoiceSeconds } from './web-voice.js';

// One ephemeral draft belongs to the current composer. A generation also
// invalidates getUserMedia promises that resolve after navigation or discard.
export function recorder(refresh: () => void, report: (message: string) => void) {
  const button = document.querySelector<HTMLButtonElement>('#mic')!;
  const strip = document.getElementById('recording')!;
  const status = document.getElementById('recordStatus')!;
  const preview = document.querySelector<HTMLAudioElement>('#preview')!;
  const discard = document.querySelector<HTMLButtonElement>('#discard')!;
  let generation = 0,
    state: 'empty' | 'requesting' | 'recording' | 'stopping' | 'preview' = 'empty';
  let stream: MediaStream | undefined, recorder: MediaRecorder | undefined;
  let tick: number | undefined,
    limit: number | undefined,
    url: string | undefined,
    clip: Blob | undefined;
  let started = 0,
    stopped = 0,
    seconds = 0;
  let enabled = false,
    locked = false;
  function draw() {
    button.hidden = !enabled || state === 'preview' || (locked && state === 'empty');
    button.disabled = locked || state === 'requesting' || state === 'stopping';
    const recording = state === 'recording';
    button.classList.toggle('recording', recording);
    button.title = recording ? 'Stop recording' : 'Record voice message (up to 60 seconds)';
    button.setAttribute('aria-label', recording ? 'Stop recording' : 'Record voice message');
    strip.hidden = !enabled || state === 'empty';
    discard.disabled = locked;
    preview.hidden = state !== 'preview';
  }
  function release() {
    window.clearInterval(tick);
    window.clearTimeout(limit);
    for (const track of stream?.getTracks() ?? []) track.stop();
    stream = undefined;
  }
  function clear() {
    generation++;
    if (recorder?.state === 'recording') recorder.stop();
    recorder = undefined;
    release();
    if (url) {
      preview.pause();
      preview.removeAttribute('src');
      preview.load();
      URL.revokeObjectURL(url);
    }
    url = undefined;
    clip = undefined;
    state = 'empty';
    status.textContent = '';
    draw();
  }
  function fail(message: string) {
    clear();
    report(message);
    refresh();
  }
  function stop() {
    if (state !== 'recording') return;
    stopped = performance.now();
    state = 'stopping';
    status.textContent = 'Preparing preview…';
    draw();
    if (recorder?.state === 'recording') recorder.stop();
    release();
  }
  button.onclick = async () => {
    if (state === 'recording') {
      stop();
      return;
    }
    if (!enabled || locked || state !== 'empty') return;
    const mime =
      typeof MediaRecorder !== 'undefined' &&
      ['audio/webm;codecs=opus', 'audio/mp4'].find((t) => MediaRecorder.isTypeSupported(t));
    if (!mime || !navigator.mediaDevices?.getUserMedia) {
      fail(
        'Recording needs microphone access on localhost or HTTPS and a browser supporting WebM or MP4.',
      );
      return;
    }
    const id = ++generation;
    report('');
    state = 'requesting';
    status.textContent = 'Waiting for microphone access…';
    refresh();
    try {
      const input = await navigator.mediaDevices.getUserMedia({ audio: true });
      if (id !== generation) {
        for (const t of input.getTracks()) t.stop();
        return;
      }
      stream = input;
      const active = (recorder = new MediaRecorder(input, {
        mimeType: mime,
        audioBitsPerSecond: 64000,
      }));
      const chunks: Blob[] = [];
      let size = 0;
      active.ondataavailable = (e) => {
        if (id !== generation || !e.data.size) return;
        size += e.data.size;
        if (size > maxVoiceBytes) {
          fail('Recording exceeded 2 MiB. Try a shorter message.');
          return;
        }
        chunks.push(e.data);
      };
      active.onerror = () => {
        if (id === generation) fail('Recording failed. Check the microphone and try again.');
      };
      active.onstop = () => {
        if (id !== generation) return;
        release();
        recorder = undefined;
        if (!size) {
          fail('No audio was captured. Try again.');
          return;
        }
        const elapsed = ((stopped || performance.now()) - started) / 1000;
        if (elapsed > maxVoiceSeconds + 1) {
          fail('The browser paused recording past the one-minute limit. Try a shorter message.');
          return;
        }
        seconds = Math.max(1, Math.min(maxVoiceSeconds, Math.round(elapsed)));
        clip = new Blob(chunks, { type: mime.split(';')[0]! });
        url = URL.createObjectURL(clip);
        preview.src = url;
        state = 'preview';
        status.textContent = seconds + ' s · Review before sending to Antigravity';
        refresh();
      };
      for (const track of input.getTracks())
        track.onended = () => {
          if (id === generation) stop();
        };
      active.start(500);
      state = 'recording';
      started = performance.now();
      stopped = 0;
      const clock = () => {
        status.textContent =
          'Recording · ' +
          Math.floor((performance.now() - started) / 1000) +
          ' / ' +
          maxVoiceSeconds +
          ' s · Tap stop to review';
      };
      clock();
      tick = window.setInterval(clock, 500);
      limit = window.setTimeout(stop, maxVoiceSeconds * 1000);
      refresh();
    } catch (e) {
      if (id === generation)
        fail(
          e instanceof DOMException && e.name === 'NotAllowedError'
            ? 'Microphone access denied. Allow the microphone in site settings and try again.'
            : 'Could not start recording. Check your microphone and browser.',
        );
    }
  };
  discard.onclick = () => {
    clear();
    refresh();
  };
  document.addEventListener('visibilitychange', () => {
    if (!document.hidden) return;
    if (state === 'requesting') {
      clear();
      refresh();
    } else stop();
  });
  window.addEventListener('pagehide', () => {
    clear();
    refresh();
  });
  return {
    clear,
    get clip() {
      return clip ? { blob: clip, seconds } : undefined;
    },
    get active() {
      return state !== 'empty';
    },
    get capturing() {
      return state !== 'empty' && state !== 'preview';
    },
    update(visible: boolean, disabled: boolean) {
      enabled = visible;
      locked = disabled;
      draw();
    },
  };
}
