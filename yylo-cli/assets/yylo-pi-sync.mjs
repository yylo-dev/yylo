import { randomBytes } from 'node:crypto';
import { mkdirSync, readFileSync, renameSync, unlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, join } from 'node:path';

const CASE_INSENSITIVE = process.platform === 'darwin' || process.platform === 'win32';
const CMD_BOUNDARY = /[\s"'`;&|()<>{}]/;

function writePointerAtomic(targetPath, sessionId, sessionFile) {
  if (!targetPath || (!sessionId && !sessionFile)) return;
  try {
    const kv = new Map();
    try {
      for (const line of readFileSync(targetPath, 'utf8').split(/\r?\n/)) {
        const idx = line.indexOf('=');
        if (idx > 0) kv.set(line.slice(0, idx), line.slice(idx + 1));
      }
    } catch {}
    if (!kv.has('harness')) kv.set('harness', 'pi');
    if (sessionId) kv.set('session_id', String(sessionId).replace(/[\r\n\0]/g, ''));
    if (sessionFile) kv.set('session_path', String(sessionFile).replace(/[\r\n\0]/g, ''));
    kv.set('updated_at', String(Math.floor(Date.now() / 1000)));
    const body = Array.from(kv, ([k, v]) => `${k}=${v}`).join('\n') + '\n';
    const dir = dirname(targetPath);
    mkdirSync(dir, { recursive: true });
    // Dot-prefixed sibling temp file so scope::list_refs ignores in-flight writes.
    const nonce = randomBytes(4).toString('hex');
    const tmp = join(dir, `.tmp.${basename(targetPath)}.${process.pid}.${nonce}`);
    try {
      writeFileSync(tmp, body, { encoding: 'utf8', flag: 'wx', mode: 0o600 });
      renameSync(tmp, targetPath);
    } catch {
      try {
        unlinkSync(tmp);
      } catch {}
    }
  } catch {}
}

function listEnv(name) {
  return (process.env[name] || '')
    .split(/\r?\n/)
    .map((s) => s.trim())
    .filter(Boolean);
}

function normalizeCmd(s) {
  return s.trim().replace(/\s+/g, ' ');
}

function normalizePathStr(p) {
  const replaced = String(p).trim().replace(/\\/g, '/');
  const isAbs = replaced.startsWith('/');
  const parts = [];
  for (const seg of replaced.split('/')) {
    if (!seg || seg === '.') continue;
    if (seg === '..') {
      if (parts.length > 0 && parts[parts.length - 1] !== '..') {
        parts.pop();
      } else if (!isAbs) {
        parts.push('..');
      }
    } else {
      parts.push(seg);
    }
  }
  if (isAbs) return parts.length ? '/' + parts.join('/') : '/';
  return parts.join('/');
}

function globToRegex(pat) {
  const norm = normalizePathStr(pat);
  const esc = norm
    .replace(/[.+^${}()|[\]\\]/g, '\\$&')
    .replace(/\*/g, '.*')
    .replace(/\?/g, '.');
  return new RegExp(`^${esc}$`, CASE_INSENSITIVE ? 'i' : '');
}

function stripWrapperPrefixes(tokens) {
  let i = 0;
  while (i < tokens.length) {
    const head = tokens[i].split('/').pop() || tokens[i];
    if (head.includes('=') && !head.startsWith('-') && !head.startsWith('=')) {
      i += 1;
      continue;
    }
    if (head === 'sudo') {
      i += 1;
      while (i < tokens.length) {
        const t = tokens[i];
        if (t === '--') {
          i += 1;
          break;
        }
        if (['-u', '-g', '-C', '-h', '-p', '-r', '-t', '-U'].includes(t)) {
          i += 2;
        } else if (t.startsWith('-') || t.includes('=')) {
          i += 1;
        } else {
          break;
        }
      }
    } else if (head === 'env') {
      i += 1;
      while (i < tokens.length) {
        const t = tokens[i];
        if (t === '--') {
          i += 1;
          break;
        }
        if (['-u', '-C', '-S'].includes(t)) {
          i += 2;
        } else if (t.startsWith('-') || t.includes('=')) {
          i += 1;
        } else {
          break;
        }
      }
    } else if (head === 'command' || head === 'nohup' || head === 'time' || head === 'builtin') {
      i += 1;
      while (i < tokens.length && tokens[i].startsWith('-')) {
        const end = tokens[i] === '--';
        i += 1;
        if (end) break;
      }
    } else if (head === 'exec') {
      i += 1;
      while (i < tokens.length && tokens[i].startsWith('-')) {
        if (tokens[i] === '-a') {
          i += 2;
        } else {
          const end = tokens[i] === '--';
          i += 1;
          if (end) break;
        }
      }
    } else if (head === 'nice') {
      i += 1;
      while (i < tokens.length && tokens[i].startsWith('-')) {
        i += tokens[i] === '-n' ? 2 : 1;
      }
    } else if (head === 'timeout') {
      i += 1;
      while (i < tokens.length && tokens[i].startsWith('-')) {
        i += ['-k', '-s', '--kill-after', '--signal'].includes(tokens[i]) ? 2 : 1;
      }
      if (i < tokens.length) i += 1;
    } else {
      break;
    }
  }
  return tokens.slice(i);
}

function isRootTarget(tok) {
  const trimmed = tok.trim();
  if (!trimmed.startsWith('/')) return false;
  const noStar = trimmed.endsWith('*') ? trimmed.slice(0, -1) : trimmed;
  return normalizePathStr(noStar) === '/';
}

function isRmRfRoot(tokens) {
  const bin = tokens[0].split('/').pop() || tokens[0];
  if (bin !== 'rm') return false;
  let hasR = false;
  let hasF = false;
  let targetsRoot = false;
  let afterDD = false;
  for (let i = 1; i < tokens.length; i += 1) {
    const tok = tokens[i];
    if (!afterDD && tok === '--') {
      afterDD = true;
      continue;
    }
    if (!afterDD && tok.startsWith('--')) {
      if (tok === '--recursive') hasR = true;
      else if (tok === '--force') hasF = true;
      continue;
    }
    if (!afterDD && tok.startsWith('-') && tok.length > 1) {
      for (const ch of tok.slice(1)) {
        if (ch === 'r' || ch === 'R') hasR = true;
        else if (ch === 'f') hasF = true;
      }
      continue;
    }
    if (isRootTarget(tok)) targetsRoot = true;
  }
  return hasR && hasF && targetsRoot;
}

function gitSubcommandArgs(tokens, subcmd) {
  const bin = tokens[0].split('/').pop() || tokens[0];
  if (bin !== 'git') return null;
  let i = 1;
  while (i < tokens.length && tokens[i].startsWith('-')) {
    const flag = tokens[i];
    i += 1;
    if (['-C', '-c', '--git-dir', '--work-tree', '--namespace', '--config-env'].includes(flag)) {
      i += 1;
    }
  }
  if (i < tokens.length && tokens[i] === subcmd) {
    return tokens.slice(i + 1);
  }
  return null;
}

function isGitForcePush(tokens) {
  const args = gitSubcommandArgs(tokens, 'push');
  if (!args) return false;
  return args.some(
    (tok) =>
      tok === '-f' ||
      tok === '--force' ||
      tok.startsWith('--force=') ||
      (tok.startsWith('-') && !tok.startsWith('--') && tok.length > 1 && tok.slice(1).includes('f')) ||
      (!tok.startsWith('-') && (tok.startsWith('+') || tok.includes(':+'))),
  );
}

function isGitResetHard(tokens) {
  const args = gitSubcommandArgs(tokens, 'reset');
  return Boolean(args && args.includes('--hard'));
}

function matchesBasenameRule(cmdTokens, ruleTokens) {
  if (cmdTokens.length < ruleTokens.length) return false;
  const cmdBin = cmdTokens[0].split('/').pop() || cmdTokens[0];
  const ruleBin = ruleTokens[0].split('/').pop() || ruleTokens[0];
  if (cmdBin !== ruleBin) return false;
  for (let i = 1; i < ruleTokens.length; i += 1) {
    if (cmdTokens[i] !== ruleTokens[i]) return false;
  }
  return true;
}

function joinLineContinuations(raw) {
  return String(raw).replace(/\\\r?\n/g, '');
}

function extractBalancedParen(s, start) {
  let depth = 1;
  let i = start;
  let inSingle = false;
  let inDouble = false;
  let inner = '';
  while (i < s.length) {
    const ch = s[i];
    if (inSingle) {
      if (ch === "'") inSingle = false;
      inner += ch;
      i += 1;
      continue;
    }
    if (inDouble) {
      if (ch === '\\' && i + 1 < s.length) {
        inner += ch + s[i + 1];
        i += 2;
        continue;
      }
      if (ch === '"') inDouble = false;
      inner += ch;
      i += 1;
      continue;
    }
    if (ch === '\\' && i + 1 < s.length) {
      inner += ch + s[i + 1];
      i += 2;
      continue;
    }
    if (ch === "'") {
      inSingle = true;
      inner += ch;
      i += 1;
      continue;
    }
    if (ch === '"') {
      inDouble = true;
      inner += ch;
      i += 1;
      continue;
    }
    if (ch === '(') depth += 1;
    else if (ch === ')') {
      depth -= 1;
      if (depth === 0) return [inner, i + 1];
    }
    inner += ch;
    i += 1;
  }
  return inner.trim() ? [inner, i] : null;
}

function extractBacktick(s, start) {
  let i = start;
  let inner = '';
  while (i < s.length) {
    const ch = s[i];
    if (ch === '\\' && i + 1 < s.length) {
      inner += s[i + 1];
      i += 2;
      continue;
    }
    if (ch === '`') return [inner, i + 1];
    inner += ch;
    i += 1;
  }
  return inner.trim() ? [inner, i] : null;
}

function splitShellSegments(input) {
  const segments = [];
  const nested = [];
  let cur = '';
  let i = 0;
  let inSingle = false;
  let inDouble = false;

  while (i < input.length) {
    const ch = input[i];
    if (inSingle) {
      if (ch === "'") inSingle = false;
      cur += ch;
      i += 1;
      continue;
    }
    if (inDouble) {
      if (ch === '\\' && i + 1 < input.length) {
        cur += ch + input[i + 1];
        i += 2;
        continue;
      }
      if (ch === '"') {
        inDouble = false;
        cur += ch;
        i += 1;
        continue;
      }
      if (ch === '$' && i + 1 < input.length && input[i + 1] === '(') {
        const res = extractBalancedParen(input, i + 2);
        if (res) {
          nested.push(res[0]);
          cur += input.slice(i, res[1]);
          i = res[1];
          continue;
        }
      }
      if (ch === '`') {
        const res = extractBacktick(input, i + 1);
        if (res) {
          nested.push(res[0]);
          cur += input.slice(i, res[1]);
          i = res[1];
          continue;
        }
      }
      cur += ch;
      i += 1;
      continue;
    }

    if (ch === '\\' && i + 1 < input.length) {
      cur += ch + input[i + 1];
      i += 2;
      continue;
    }
    if (ch === "'") {
      inSingle = true;
      cur += ch;
      i += 1;
      continue;
    }
    if (ch === '"') {
      inDouble = true;
      cur += ch;
      i += 1;
      continue;
    }
    if (';&|\n\r()`{}'.includes(ch)) {
      if (cur.trim()) segments.push(cur);
      cur = '';
      i += 1;
      continue;
    }
    cur += ch;
    i += 1;
  }
  if (cur.trim()) segments.push(cur);
  return { segments, nested };
}

function tokenizeShellSegment(segment) {
  const tokens = [];
  let cur = '';
  let hasToken = false;
  let inSingle = false;
  let inDouble = false;
  let i = 0;

  while (i < segment.length) {
    const ch = segment[i];
    if (inSingle) {
      if (ch === "'") inSingle = false;
      else cur += ch;
      i += 1;
      continue;
    }
    if (inDouble) {
      if (ch === '\\' && i + 1 < segment.length) {
        const nxt = segment[i + 1];
        cur += '"\\$`'.includes(nxt) ? nxt : ch + nxt;
        i += 2;
        continue;
      }
      if (ch === '"') inDouble = false;
      else cur += ch;
      i += 1;
      continue;
    }
    if (/\s/.test(ch)) {
      if (hasToken) {
        tokens.push(cur);
        cur = '';
        hasToken = false;
      }
      i += 1;
      continue;
    }
    if (ch === '\\' && i + 1 < segment.length) {
      hasToken = true;
      cur += segment[i + 1];
      i += 2;
      continue;
    }
    if (ch === "'") {
      hasToken = true;
      inSingle = true;
      i += 1;
      continue;
    }
    if (ch === '"') {
      hasToken = true;
      inDouble = true;
      i += 1;
      continue;
    }
    hasToken = true;
    cur += ch;
    i += 1;
  }
  if (hasToken) tokens.push(cur);
  return tokens;
}

function extractShellSubcommand(tokens) {
  if (tokens.length < 2) return null;
  const bin = tokens[0].split('/').pop() || tokens[0];
  if (bin === 'eval') {
    const joined = tokens.slice(1).join(' ');
    return joined.trim() ? joined : null;
  }
  if (['sh', 'bash', 'zsh', 'dash', 'ksh', 'fish'].includes(bin)) {
    for (let i = 1; i < tokens.length; i += 1) {
      const t = tokens[i];
      if (t === '--') break;
      if (t === '-c' || (t.startsWith('-') && !t.startsWith('--') && t.length > 1 && t.slice(1).includes('c'))) {
        return i + 1 < tokens.length ? tokens[i + 1] : null;
      }
      if (!t.startsWith('-')) break;
    }
  }
  return null;
}

function collectCommandSegments(cmd, depth = 0) {
  if (depth > 4 || !cmd) return [];
  const joined = joinLineContinuations(cmd);
  const { segments, nested } = splitShellSegments(joined);
  const out = [];
  const nestedScripts = [...nested];

  for (const seg of segments) {
    const rawNorm = normalizeCmd(seg);
    if (!rawNorm) continue;
    const tokens = tokenizeShellSegment(seg);
    if (!tokens.length) continue;
    const stripped = stripWrapperPrefixes(tokens);
    const sub = extractShellSubcommand(stripped);
    if (sub) nestedScripts.push(sub);
    out.push({ rawNorm, tokens, tokensJoined: tokens.join(' ') });
  }

  for (const sub of nestedScripts) {
    out.push(...collectCommandSegments(sub, depth + 1));
  }
  return out;
}

function exactBoundaryMatch(haystack, needle) {
  if (!haystack || !needle) return false;
  let idx = 0;
  while ((idx = haystack.indexOf(needle, idx)) !== -1) {
    const beforeOk = idx === 0 || CMD_BOUNDARY.test(haystack[idx - 1]);
    const end = idx + needle.length;
    const afterOk = end === haystack.length || CMD_BOUNDARY.test(haystack[end]);
    if (beforeOk && afterOk) return true;
    idx += 1;
  }
  return false;
}

function commandMatchesRule(rawCmd, normalizedPat) {
  if (!rawCmd || !normalizedPat) return false;
  const ruleTokens = normalizedPat.split(' ').filter(Boolean);
  if (!ruleTokens.length) return false;
  const checkRmRoot = normalizedPat === 'rm -rf /';
  const checkGitForcePush = normalizedPat === 'git push --force';
  const checkGitPush = normalizedPat === 'git push';
  const checkGitResetHard = normalizedPat === 'git reset --hard';

  const segments = collectCommandSegments(rawCmd, 0);
  for (const seg of segments) {
    if (exactBoundaryMatch(seg.rawNorm, normalizedPat) || exactBoundaryMatch(seg.tokensJoined, normalizedPat)) {
      return true;
    }
    const cmdTokens = stripWrapperPrefixes(seg.tokens);
    if (!cmdTokens.length) continue;

    if (checkRmRoot && isRmRfRoot(cmdTokens)) return true;
    if (checkGitForcePush && isGitForcePush(cmdTokens)) return true;
    if (checkGitPush && gitSubcommandArgs(cmdTokens, 'push') !== null) return true;
    if (checkGitResetHard && isGitResetHard(cmdTokens)) return true;
    if (matchesBasenameRule(cmdTokens, ruleTokens)) return true;
  }
  return false;
}

function matchDeniedPath(rawPath, denyPaths) {
  if (!rawPath || !denyPaths.length) return null;
  const norm = normalizePathStr(rawPath);
  if (!norm) return null;
  const base = basename(norm);
  for (const [raw, rx] of denyPaths) {
    if (rx.test(norm) || rx.test(base)) {
      return raw;
    }
  }
  return null;
}

function findDeniedPathInCommand(rawCmd, denyPaths) {
  if (!rawCmd || !denyPaths.length) return null;
  const joined = joinLineContinuations(rawCmd);
  for (const segment of joined.split(/[;&|()`\n\r<>{},]/)) {
    for (const rawTok of segment.trim().split(/\s+/)) {
      if (!rawTok) continue;
      const stripped = rawTok
        .replace(/^[<>0-9&]+/, '')
        .replace(/^["',;]+|["',;]+$/g, '');
      if (!stripped) continue;
      const eqIdx = stripped.indexOf('=');
      const candidates =
        eqIdx > 0
          ? [stripped, stripped.slice(eqIdx + 1).replace(/^["']+|["']+$/g, '')]
          : [stripped];
      for (const cand of candidates) {
        if (!cand || cand.startsWith('-')) continue;
        const matched = matchDeniedPath(cand, denyPaths);
        if (matched) return matched;
      }
    }
  }
  return null;
}

const PATH_INPUT_KEYS = [
  'path',
  'file_path',
  'filePath',
  'filepath',
  'file',
  'filename',
  'target_file',
  'targetFile',
  'target',
  'destination',
  'dest',
  'source',
  'src',
  'old_path',
  'new_path',
  'from',
  'to',
  'paths',
  'files',
];

function collectInputPaths(input) {
  const out = [];
  if (!input || typeof input !== 'object') return out;
  for (const key of PATH_INPUT_KEYS) {
    const val = input[key];
    if (typeof val === 'string' && val.trim()) {
      out.push(val);
    } else if (Array.isArray(val)) {
      for (const item of val) {
        if (typeof item === 'string' && item.trim()) out.push(item);
      }
    }
  }
  return out;
}

function sliceUtf8Head(buf, maxBytes) {
  if (maxBytes <= 0) return '';
  if (buf.length <= maxBytes) return buf.toString('utf8');
  let end = maxBytes;
  while (end > 0 && (buf[end] & 0xc0) === 0x80) end -= 1;
  return buf.subarray(0, end).toString('utf8');
}

function sliceUtf8Tail(buf, maxBytes) {
  if (maxBytes <= 0) return '';
  if (buf.length <= maxBytes) return buf.toString('utf8');
  let start = buf.length - maxBytes;
  while (start < buf.length && (buf[start] & 0xc0) === 0x80) start += 1;
  return buf.subarray(start).toString('utf8');
}

export default function yyloPiSync(pi) {
  let lastSessionFile = '';
  const sync = (ev, ctx) => {
    const file = ev?.sessionFile || ctx?.sessionManager?.getSessionFile?.() || '';
    if (file) lastSessionFile = file;
    const id = ev?.sessionId || ctx?.sessionManager?.getSessionId?.() || basename(file, '.jsonl');
    writePointerAtomic(process.env.YYLO_SCOPE_FILE, id, file);
    writePointerAtomic(process.env.YYLO_REF_FILE, id, file);
  };
  // Pi 1.10.0 emits `session_start` for startup, /new, /resume, /fork, and /reload.
  pi.on('session_start', sync);
  pi.on('session_switch', sync);
  pi.on('session_fork', sync);

  // Best-effort cleanup of empty pre-seeded session files (<= 1 non-empty line, e.g. immediate Ctrl+C).
  pi.on('session_shutdown', (ev, ctx) => {
    const file = ev?.sessionFile || ctx?.sessionManager?.getSessionFile?.() || lastSessionFile || '';
    if (!file) return;
    try {
      const raw = readFileSync(file, 'utf8');
      const nonEmptyLines = raw.split(/\r?\n/).filter((line) => line.trim().length > 0);
      if (
        nonEmptyLines.length === 0 ||
        (nonEmptyLines.length === 1 && nonEmptyLines[0].includes('"type":"session"'))
      ) {
        unlinkSync(file);
      }
    } catch {}
  });

  const denyCommands = listEnv('YYLO_DENY_COMMANDS').map(normalizeCmd).filter(Boolean);
  const confirmCommands = listEnv('YYLO_CONFIRM_COMMANDS').map(normalizeCmd).filter(Boolean);
  const denyPaths = listEnv('YYLO_DENY_PATHS').map((p) => [p, globToRegex(p)]);
  if (denyCommands.length || confirmCommands.length || denyPaths.length) {
    pi.on('tool_call', async (ev, ctx) => {
      const input = ev?.input || {};
      const cmd = typeof input.command === 'string' ? input.command : '';
      if (cmd) {
        const matchedDeny = denyCommands.find((pat) => commandMatchesRule(cmd, pat));
        if (matchedDeny) {
          return { block: true, reason: `YYLO safeguard blocked denied command (${matchedDeny})` };
        }
        const matchedCmdPath = findDeniedPathInCommand(cmd, denyPaths);
        if (matchedCmdPath) {
          return {
            block: true,
            reason: `YYLO safeguard blocked command accessing denied path (${matchedCmdPath})`,
          };
        }
        const matchedConfirm = confirmCommands.find((pat) => commandMatchesRule(cmd, pat));
        if (matchedConfirm) {
          if (ctx?.hasUI && typeof ctx?.ui?.confirm === 'function') {
            let approved = false;
            try {
              approved = Boolean(
                await ctx.ui.confirm(
                  'Confirm command',
                  `Allow command matching YYLO confirm_commands rule "${matchedConfirm}"?\n\n${cmd}`,
                ),
              );
            } catch {
              approved = false;
            }
            if (!approved) {
              return {
                block: true,
                reason: `Blocked by YYLO safeguard (confirm_commands declined): ${matchedConfirm}`,
              };
            }
          } else {
            return {
              block: true,
              reason: `Blocked by YYLO safeguard (confirm_commands requires interactive confirmation): ${matchedConfirm}`,
            };
          }
        }
      }
      for (const rawPath of collectInputPaths(input)) {
        const matched = matchDeniedPath(rawPath, denyPaths);
        if (matched) {
          return { block: true, reason: `YYLO safeguard blocked denied path (${matched})` };
        }
      }
      return undefined;
    });
  }

  const maxBytes = Number.parseInt(process.env.YYLO_MAX_TOOL_OUTPUT_BYTES || '0', 10);
  if (Number.isFinite(maxBytes) && maxBytes > 0) {
    pi.on('tool_result', (ev) => {
      if (!ev) return undefined;
      const isStr = typeof ev.content === 'string';
      const blocks = Array.isArray(ev.content) ? ev.content : null;
      const fullText = isStr
        ? ev.content
        : blocks
          ? blocks
              .filter((b) => b && b.type === 'text' && typeof b.text === 'string')
              .map((b) => b.text)
              .join('\n')
          : '';
      if (!fullText) return undefined;
      const buf = Buffer.from(fullText, 'utf8');
      if (buf.length <= maxBytes) return undefined;

      const nonce = randomBytes(6).toString('hex');
      const receipt = join(tmpdir(), `yylo-tool-output-${process.pid}-${nonce}.txt`);
      let receiptSaved = false;
      try {
        writeFileSync(receipt, buf, { flag: 'wx', mode: 0o600 });
        receiptSaved = true;
      } catch {}

      const marker = receiptSaved
        ? `\n... [YYLO truncated ${buf.length} bytes to <= ${maxBytes}; full output: ${receipt}] ...\n`
        : `\n... [YYLO truncated ${buf.length} bytes to <= ${maxBytes}] ...\n`;
      const markerBytes = Buffer.byteLength(marker, 'utf8');
      const budget = Math.max(0, maxBytes - markerBytes);
      const headBudget = Math.floor(budget * 0.65);
      const tailBudget = budget - headBudget;
      const summary =
        budget > 0
          ? `${sliceUtf8Head(buf, headBudget)}${marker}${sliceUtf8Tail(buf, tailBudget)}`
          : sliceUtf8Head(Buffer.from(marker, 'utf8'), maxBytes);

      if (isStr) return { content: summary };
      const nonText = blocks.filter((b) => !(b && b.type === 'text' && typeof b.text === 'string'));
      return { content: [{ type: 'text', text: summary }, ...nonText] };
    });
  }
}
