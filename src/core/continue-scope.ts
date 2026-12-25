import { createHash } from 'node:crypto';
import * as childProcess from 'node:child_process';
import * as path from 'node:path';
import fs from 'fs-extra';

import {
  getSessionMetadataDirectory,
  SESSION_CONTINUITY_SHARED_LOCK_NAME,
  withSessionMetadataLock,
  writeSessionMetadataFileAtomic,
} from './session-metadata.js';

export const CONTINUE_SESSION_ENV_KEY_BASE = 'YYLO_LAST_SESSION_ID';
export const CONTINUE_SETTINGS_ENV_KEY_BASE = 'YYLO_LAST_EXECUTION_SETTINGS';
export const CONTINUE_SCOPE_OVERRIDE_ENV_KEY = 'YYLO_CONTINUE_SCOPE';

const CONTINUE_SCOPE_RUNTIME_FILE_NAME = 'continue_scope_runtime.json';
const CONTINUE_SCOPE_RUNTIME_VERSION = 1;
const CONTINUE_SCOPE_DIGEST_LENGTH = 16;
const CONTINUE_SCOPE_SHORT_HASH_LENGTH = 6;
const CONTINUE_SCOPE_FULL_HASH_PATTERN = /^SCOPE_[A-F0-9]{16}$/;
const CONTINUE_SCOPE_SHORT_HASH_PATTERN = /^[A-F0-9]{5,6}$/;

const CONTINUE_SCOPE_ENV_MARKERS: ReadonlyArray<string> = [
  'TMUX_PANE',
  'WEZTERM_PANE',
  'KITTY_WINDOW_ID',
  'KITTY_PID',
  'TERM_SESSION_ID',
  'WT_SESSION',
  'ZELLIJ_PANE_ID',
  'STY',
  'WINDOWID',
  'SSH_TTY',
];

const CONTINUE_SCOPE_PARENT_LINEAGE_DEPTH = 8;
interface ContinueScopeRuntimeEntry {
  pid: number;
  startedAt: string;
}

interface ContinueScopeRuntimeDocument {
  version: number;
  scopes: Record<string, ContinueScopeRuntimeEntry>;
}

export interface ContinueScopeContext {
  scopeDescriptor: string;
  scopeHash: string;
  shortHash: string;
  scopeSource: string;
  sessionEnvKey: string;
  settingsEnvKey: string;
}

export interface ContinueScopeParentRequest {
  env?: NodeJS.ProcessEnv;
  parentPid: number;
  workingDirectory: string;
}

export type ContinueScopeStatus = 'running' | 'finished' | 'not_found' | 'error';

export interface ContinueScopeStatusResult {
  status: ContinueScopeStatus;
  hash: string;
  fullHash: string;
  scopeSource: string;
  sessionEnvKey: string;
  settingsEnvKey: string;
  sessionId: string | null;
  isCurrentScope: boolean;
  pid: number | null;
  reason?: string;
}

function buildScopeHashes(scopeDescriptor: string): { scopeHash: string; shortHash: string } {
  const digest = createHash('sha256')
    .update(scopeDescriptor)
    .digest('hex')
    .slice(0, CONTINUE_SCOPE_DIGEST_LENGTH)
    .toUpperCase();

  return {
    scopeHash: `SCOPE_${digest}`,
    shortHash: digest.slice(0, CONTINUE_SCOPE_SHORT_HASH_LENGTH),
  };
}

function canonicalizeWorkingDirectory(workingDirectory: string): string {
  const candidate = workingDirectory.trim() || process.cwd();
  const absolutePath = path.resolve(candidate);

  try {
    return fs.realpathSync(absolutePath);
  } catch {
    return absolutePath;
  }
}

function resolveParentPid(pid: number): number | null {
  if (!Number.isInteger(pid) || pid <= 1) {
    return null;
  }

  try {
    const output = childProcess
      .execFileSync('ps', ['-o', 'ppid=', '-p', String(pid)], {
        encoding: 'utf-8',
        stdio: ['ignore', 'pipe', 'ignore'],
        timeout: 500,
      })
      .trim();
    const parentPid = Number(output);
    return Number.isInteger(parentPid) && parentPid > 0 ? parentPid : null;
  } catch {
    return null;
  }
}

// Process-local only: never export a scope override to tools or nested shells.
let retainedLauncherPid: number | undefined;
let invocationLineage: { parent: number; value: string } | undefined;
export function noteRetainedContinueLauncher(): void {
  retainedLauncherPid = process.ppid;
  invocationLineage = undefined;
}

function buildParentShellLineage(fallbackParentPid: number): string {
  // Session lookup, liveness and persistence must all use the same ancestry,
  // even when a grandparent exits during a long provider run. Never cache a
  // script caller's arbitrary PID or the project/terminal part of the key.
  if (fallbackParentPid === process.ppid && invocationLineage?.parent === fallbackParentPid) {
    return invocationLineage.value;
  }
  const lineage: number[] = [];
  // The admitted child of a retained-runtime hop has a fresh launcher PID
  // on every invocation. Start at the launcher's caller, just like direct yy.
  let currentPid = fallbackParentPid === retainedLauncherPid
    ? resolveParentPid(fallbackParentPid) ?? fallbackParentPid : fallbackParentPid;

  for (let depth = 0; depth < CONTINUE_SCOPE_PARENT_LINEAGE_DEPTH; depth += 1) {
    if (!Number.isInteger(currentPid) || currentPid <= 0 || lineage.includes(currentPid)) {
      break;
    }

    lineage.push(currentPid);
    const parentPid = resolveParentPid(currentPid);
    if (!parentPid) {
      break;
    }
    currentPid = parentPid;
  }

  const value = lineage.length > 0 ? lineage.join('>') : String(fallbackParentPid);
  if (fallbackParentPid === process.ppid) invocationLineage = { parent: fallbackParentPid, value };
  return value;
}

function selectStableTerminalScopeMarkers(env: NodeJS.ProcessEnv): string[] {
  for (const envKey of CONTINUE_SCOPE_ENV_MARKERS) {
    const rawValue = env[envKey];
    if (typeof rawValue !== 'string') {
      continue;
    }

    const markerValue = rawValue.trim();
    if (!markerValue) {
      continue;
    }

    return [`${envKey}:${markerValue}`];
  }
  return [];
}

function formatScopeMarkerSource(markers: ReadonlyArray<string>): string {
  return markers.map((marker) => marker.split(':', 1)[0]).join('+');
}

function buildContextFromHash(fullHash: string, scopeSource: string): ContinueScopeContext {
  const digest = fullHash.slice('SCOPE_'.length);
  return {
    scopeDescriptor: '',
    scopeHash: fullHash,
    shortHash: digest.slice(0, CONTINUE_SCOPE_SHORT_HASH_LENGTH),
    scopeSource,
    sessionEnvKey: `${CONTINUE_SESSION_ENV_KEY_BASE}_${fullHash}`,
    settingsEnvKey: `${CONTINUE_SETTINGS_ENV_KEY_BASE}_${fullHash}`,
  };
}

function getRuntimeFilePath(workingDirectory: string): string {
  return path.join(getSessionMetadataDirectory(workingDirectory), CONTINUE_SCOPE_RUNTIME_FILE_NAME);
}

function parseRuntimeDocument(raw: string): ContinueScopeRuntimeDocument {
  try {
    const parsed = JSON.parse(raw) as unknown;
    if (!parsed || typeof parsed !== 'object') {
      return { version: CONTINUE_SCOPE_RUNTIME_VERSION, scopes: {} };
    }

    const record = parsed as Record<string, unknown>;
    const scopesValue = record.scopes;
    if (!scopesValue || typeof scopesValue !== 'object' || Array.isArray(scopesValue)) {
      return { version: CONTINUE_SCOPE_RUNTIME_VERSION, scopes: {} };
    }

    const scopes: Record<string, ContinueScopeRuntimeEntry> = {};
    for (const [key, value] of Object.entries(scopesValue as Record<string, unknown>)) {
      if (!CONTINUE_SCOPE_FULL_HASH_PATTERN.test(key)) {
        continue;
      }
      if (!value || typeof value !== 'object') {
        continue;
      }
      const entry = value as Record<string, unknown>;
      const pid = typeof entry.pid === 'number' && Number.isFinite(entry.pid) ? entry.pid : null;
      const startedAt = typeof entry.startedAt === 'string' ? entry.startedAt : null;
      if (pid === null || !startedAt) {
        continue;
      }
      scopes[key] = { pid, startedAt };
    }

    return {
      version: CONTINUE_SCOPE_RUNTIME_VERSION,
      scopes,
    };
  } catch {
    return { version: CONTINUE_SCOPE_RUNTIME_VERSION, scopes: {} };
  }
}

async function readRuntimeDocument(runtimeFilePath: string): Promise<ContinueScopeRuntimeDocument> {
  try {
    const raw = await fs.readFile(runtimeFilePath, 'utf-8');
    return parseRuntimeDocument(raw);
  } catch {
    return { version: CONTINUE_SCOPE_RUNTIME_VERSION, scopes: {} };
  }
}

async function writeRuntimeDocument(
  runtimeFilePath: string,
  document: ContinueScopeRuntimeDocument,
): Promise<void> {
  await writeSessionMetadataFileAtomic(runtimeFilePath, JSON.stringify(document, null, 2));
}

async function mutateRuntimeDocument<T>(
  workingDirectory: string,
  mutation: (document: ContinueScopeRuntimeDocument, runtimeFilePath: string) => Promise<T>,
): Promise<T> {
  const metadataDirectory = getSessionMetadataDirectory(workingDirectory);
  return withSessionMetadataLock(metadataDirectory, SESSION_CONTINUITY_SHARED_LOCK_NAME, async () => {
    const runtimeFilePath = getRuntimeFilePath(workingDirectory);
    const document = await readRuntimeDocument(runtimeFilePath);
    return mutation(document, runtimeFilePath);
  });
}

function isProcessAlive(pid: number): boolean {
  if (!Number.isInteger(pid) || pid <= 0) {
    return false;
  }

  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code;
    if (code === 'EPERM') {
      return true;
    }
    return false;
  }
}

/** Read-only liveness proof used while the caller holds the shared continuity lock. */
export async function getProvenLiveContinueScopeHashes(
  workingDirectory: string,
  alive: (pid: number) => boolean = isProcessAlive,
): Promise<Set<string>> {
  const document = await readRuntimeDocument(getRuntimeFilePath(workingDirectory));
  return new Set(
    Object.entries(document.scopes)
      .filter(([, entry]) => alive(entry.pid))
      .map(([scopeHash]) => scopeHash),
  );
}

function resolveTargetScopeHash(
  requestedHash: string | undefined,
  currentScope: ContinueScopeContext,
  knownHashes: ReadonlySet<string>,
): { scopeHash: string; isCurrentScope: boolean } {
  if (!requestedHash || !requestedHash.trim()) {
    return {
      scopeHash: currentScope.scopeHash,
      isCurrentScope: true,
    };
  }

  const normalized = requestedHash.trim().toUpperCase();
  if (CONTINUE_SCOPE_FULL_HASH_PATTERN.test(normalized)) {
    return {
      scopeHash: normalized,
      isCurrentScope: normalized === currentScope.scopeHash,
    };
  }

  if (CONTINUE_SCOPE_SHORT_HASH_PATTERN.test(normalized)) {
    const candidates = [...knownHashes].filter((hash) =>
      hash.slice('SCOPE_'.length).startsWith(normalized),
    );

    if (candidates.length === 1) {
      const [candidate] = candidates;
      return {
        scopeHash: candidate!,
        isCurrentScope: candidate === currentScope.scopeHash,
      };
    }

    if (candidates.length > 1) {
      throw new Error(`Ambiguous continue scope hash '${requestedHash}'. Use full SCOPE_<HASH> value.`);
    }

    throw new Error(
      `Unknown continue scope hash '${requestedHash}'. Run 'yylo continue-scope --json' to list the current scope hash.`,
    );
  }

  throw new Error(
    `Invalid hash '${requestedHash}'. Use a 5-6 character hash prefix or full SCOPE_<16 HEX> hash.`,
  );
}

export function resolveContinueScopeContext(
  env: NodeJS.ProcessEnv = process.env,
  fallbackParentPid: number = process.ppid,
  workingDirectory: string = process.cwd(),
): ContinueScopeContext {
  const overrideScope = env[CONTINUE_SCOPE_OVERRIDE_ENV_KEY]?.trim();
  let scopeDescriptor = '';
  let scopeSource = '';

  if (overrideScope) {
    scopeDescriptor = `${CONTINUE_SCOPE_OVERRIDE_ENV_KEY}:${overrideScope}`;
    scopeSource = CONTINUE_SCOPE_OVERRIDE_ENV_KEY;
  } else {
    const projectPath = canonicalizeWorkingDirectory(workingDirectory);
    const stableTerminalMarkers = selectStableTerminalScopeMarkers(env);

    if (stableTerminalMarkers.length > 0) {
      scopeDescriptor = [
        `PROJECT:${projectPath}`,
        `STABLE_TERMINAL:${stableTerminalMarkers.join('|')}`,
      ].join('\n');
      scopeSource = `project+stable_terminal+${formatScopeMarkerSource(stableTerminalMarkers)}`;
    } else {
      const shellLineage = buildParentShellLineage(fallbackParentPid);
      scopeDescriptor = [
        `PROJECT:${projectPath}`,
        `SHELL_LINEAGE:${shellLineage}`,
      ].join('\n');
      scopeSource = 'project+shell_lineage';
    }
  }

  const hashes = buildScopeHashes(scopeDescriptor);

  return {
    scopeDescriptor,
    scopeHash: hashes.scopeHash,
    shortHash: hashes.shortHash,
    scopeSource,
    sessionEnvKey: `${CONTINUE_SESSION_ENV_KEY_BASE}_${hashes.scopeHash}`,
    settingsEnvKey: `${CONTINUE_SETTINGS_ENV_KEY_BASE}_${hashes.scopeHash}`,
  };
}

/**
 * Resolve the scope seen by a process whose direct parent is `parentPid`.
 * Script callers use this instead of recreating descriptor/hash/key semantics.
 */
export function resolveContinueScopeContextForParent(
  request: ContinueScopeParentRequest,
): ContinueScopeContext {
  if (!Number.isInteger(request.parentPid) || request.parentPid <= 0) {
    throw new Error('Continue scope parent PID must be a positive integer.');
  }

  return resolveContinueScopeContext(
    request.env ?? process.env,
    request.parentPid,
    request.workingDirectory,
  );
}

export async function markContinueScopeRunning(
  workingDirectory: string,
  context: ContinueScopeContext,
  pid: number = process.pid,
): Promise<void> {
  await mutateRuntimeDocument(workingDirectory, async (document, runtimeFilePath) => {
    document.scopes[context.scopeHash] = {
      pid,
      startedAt: new Date().toISOString(),
    };
    await writeRuntimeDocument(runtimeFilePath, document);
  });
}

export async function clearContinueScopeRunning(
  workingDirectory: string,
  context: ContinueScopeContext,
): Promise<void> {
  await mutateRuntimeDocument(workingDirectory, async (document, runtimeFilePath) => {
    if (!document.scopes[context.scopeHash]) return;
    delete document.scopes[context.scopeHash];
    if (Object.keys(document.scopes).length === 0) {
      await fs.remove(runtimeFilePath);
      return;
    }
    await writeRuntimeDocument(runtimeFilePath, document);
  });
}

export async function resolveContinueScopeStatus(options: {
  workingDirectory: string;
  requestedHash?: string;
  env?: NodeJS.ProcessEnv;
  currentScope?: ContinueScopeContext;
}): Promise<ContinueScopeStatusResult> {
  const env = options.env || process.env;
  const currentScope = options.currentScope || resolveContinueScopeContext(env, process.ppid, options.workingDirectory);
  const runtimeFilePath = getRuntimeFilePath(options.workingDirectory);
  const runtimeDocument = await readRuntimeDocument(runtimeFilePath);
  const continuity = await import('./session-continuity-state.js');
  const continuityDocument = await continuity.loadSessionContinuityDocument(options.workingDirectory);

  const knownHashes = new Set<string>([
    ...Object.keys(runtimeDocument.scopes),
    ...Object.keys(continuityDocument.scopes),
    currentScope.scopeHash,
  ]);

  const { scopeHash, isCurrentScope } = resolveTargetScopeHash(
    options.requestedHash,
    currentScope,
    knownHashes,
  );

  const context = isCurrentScope
    ? currentScope
    : buildContextFromHash(scopeHash, 'hash_lookup');

  const storedScope = continuityDocument.scopes[scopeHash];
  const storedSessionId = storedScope?.branches[storedScope.active]?.session_id?.trim() || null;
  const runtimeEntry = runtimeDocument.scopes[scopeHash];
  if (runtimeEntry) {
    if (isProcessAlive(runtimeEntry.pid)) {
      return {
        status: 'running',
        hash: context.shortHash,
        fullHash: context.scopeHash,
        scopeSource: context.scopeSource,
        sessionEnvKey: context.sessionEnvKey,
        settingsEnvKey: context.settingsEnvKey,
        sessionId: storedSessionId,
        isCurrentScope,
        pid: runtimeEntry.pid,
      };
    }

    await mutateRuntimeDocument(options.workingDirectory, async (latestDocument, latestPath) => {
      const latestEntry = latestDocument.scopes[scopeHash];
      if (!latestEntry || latestEntry.pid !== runtimeEntry.pid || isProcessAlive(latestEntry.pid)) return;
      delete latestDocument.scopes[scopeHash];
      if (Object.keys(latestDocument.scopes).length === 0) {
        await fs.remove(latestPath);
      } else {
        await writeRuntimeDocument(latestPath, latestDocument);
      }
    });

    return {
      status: 'error',
      hash: context.shortHash,
      fullHash: context.scopeHash,
      scopeSource: context.scopeSource,
      sessionEnvKey: context.sessionEnvKey,
      settingsEnvKey: context.settingsEnvKey,
      sessionId: storedSessionId,
      isCurrentScope,
      pid: runtimeEntry.pid,
      reason: 'stale_runtime_marker',
    };
  }

  const sessionId = storedSessionId;
  const hasSettings = storedScope?.settings !== null && storedScope?.settings !== undefined;

  if (!sessionId && !hasSettings) {
    return {
      status: 'not_found',
      hash: context.shortHash,
      fullHash: context.scopeHash,
      scopeSource: context.scopeSource,
      sessionEnvKey: context.sessionEnvKey,
      settingsEnvKey: context.settingsEnvKey,
      sessionId: null,
      isCurrentScope,
      pid: null,
    };
  }

  if (sessionId && hasSettings) {
    return {
      status: 'finished',
      hash: context.shortHash,
      fullHash: context.scopeHash,
      scopeSource: context.scopeSource,
      sessionEnvKey: context.sessionEnvKey,
      settingsEnvKey: context.settingsEnvKey,
      sessionId,
      isCurrentScope,
      pid: null,
    };
  }

  return {
    status: 'error',
    hash: context.shortHash,
    fullHash: context.scopeHash,
    scopeSource: context.scopeSource,
    sessionEnvKey: context.sessionEnvKey,
    settingsEnvKey: context.settingsEnvKey,
    sessionId,
    isCurrentScope,
    pid: null,
    reason: 'invalid_snapshot',
  };
}
