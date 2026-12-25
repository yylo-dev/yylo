import { execFile, execFileSync } from 'node:child_process';
import { promisify } from 'node:util';
import * as path from 'node:path';
import { existsSync as requireExists, lstatSync, readFileSync, realpathSync, statSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { buildChildProcessEnvironment } from '../core/child-process-environment.js';

const resolverDirectory = path.dirname(fileURLToPath(import.meta.url));
const PACKAGED_CONTROLLER_RESOLVER = [
  path.resolve(resolverDirectory, '../templates/scripts/controller_resolver.py'), // source utils or bundled CLI
  path.resolve(resolverDirectory, 'templates/scripts/controller_resolver.py'), // bundled library
].find((candidate) => requireExists(candidate))
  ?? path.resolve(resolverDirectory, '../templates/scripts/controller_resolver.py');

export type ControllerOperation = 'diagnostic' | 'kanban' | 'orchestration' | 'session-write' | 'product-edit';
export type WorkspaceRole = 'controller' | 'controller-retired' | 'task' | 'integration-owner' | 'unregistered' | 'simple';

function discoveryDirectory(cwd: string): string {
  try { return realpathSync(cwd); } catch { return path.resolve(cwd); }
}

/** Discovery hint only. The installed resolver validates bytes and Git authority. */
export function hasSimpleWorkspaceHint(cwd: string): boolean {
  let directory = discoveryDirectory(cwd);
  while (true) {
    if (requireExists(path.join(directory, '.yylo-simple-init'))) return true;
    const marker = path.join(directory, '.juno_task/config.json');
    if (requireExists(marker)) {
      try {
        const raw = JSON.parse(readFileSync(marker, 'utf8'));
        const workspace = raw?.controllerWorkspace;
        if (workspace !== undefined && workspace?.mode !== 'metadata-only' && !(workspace?.mode === undefined && workspace?.enabled === true)) return true;
      } catch { return true; }
    }
    if (requireExists(path.join(directory, '.git')) || directory === path.dirname(directory)) return false;
    directory = path.dirname(directory);
  }
}

export interface ControllerResolution {
  path: string;
  current_root: string;
  resolver: 'installed' | 'missing';
  source: 'environment' | 'registration' | 'primary-worktree' | 'non-git-current-root' | 'current-root' | 'workspace-config';
  workspace_mode?: 'simple';
  workspace_version?: 1;
  invocation_cwd?: string;
  capabilities?: readonly string[];
  expected_branch: string | null;
  actual_branch: string | null;
  role: WorkspaceRole;
  enforcement: 'off' | 'warn' | 'strict';
  operation: ControllerOperation;
  valid: boolean;
  diagnostics: string[];
  controller_workspace?: { passed: boolean; checks: Record<string, boolean> } | null;
}

function findResolver(workingDirectory: string, trustedResolver: boolean): string {
  let search = discoveryDirectory(workingDirectory);
  let resolver = trustedResolver
    ? PACKAGED_CONTROLLER_RESOLVER
    : path.join(search, '.juno_task', 'scripts', 'controller_resolver.py');
  while (!trustedResolver && !requireExists(resolver) && !requireExists(path.join(search, '.git')) && search !== path.dirname(search)) {
    search = path.dirname(search);
    resolver = path.join(search, '.juno_task', 'scripts', 'controller_resolver.py');
  }
  return resolver;
}

/** Resolve a selected project without blocking other web sessions or inheriting
 * the listener's routing assertions. Follow CLI discovery, but run packaged
 * resolver code instead of executing a script supplied by the selected project.
 */
export async function childProfileDirectory(workingDirectory: string): Promise<string> {
  const simple = hasSimpleWorkspaceHint(workingDirectory);
  if (!simple && !requireExists(findResolver(workingDirectory, false))) return workingDirectory;
  const env = buildChildProcessEnvironment(process.env, { PYTHONDONTWRITEBYTECODE: '1' });
  delete env.JUNO_TASK_ROOT;
  delete env.JUNO_CONTROLLER_BRANCH;
  delete env.JUNO_WORKSPACE_ROLE;
  const { stdout } = await promisify(execFile)('python3', [
    PACKAGED_CONTROLLER_RESOLVER, '--cwd', workingDirectory, '--operation', 'diagnostic',
    '--ignore-environment-assertions',
  ], { cwd: workingDirectory, env, encoding: 'utf8', timeout: 15000, maxBuffer: 1024 * 1024 });
  return path.resolve((JSON.parse(stdout) as ControllerResolution).path);
}

interface CachedControllerResolution {
  fingerprint: string;
  value: ControllerResolution;
}

const controllerResolutionCache = new Map<string, CachedControllerResolution>();

function statStamp(filePath: string): string {
  try {
    const st = statSync(filePath);
    return `${st.size}:${st.mtimeMs}:${st.ctimeMs}`;
  } catch {
    return 'missing';
  }
}

function resolverCacheFingerprint(
  workingDirectory: string,
  env: NodeJS.ProcessEnv,
): string | null {
  if (env.GIT_DIR || env.GIT_COMMON_DIR || env.GIT_WORK_TREE || env.GIT_CONFIG_GLOBAL || env.GIT_CONFIG_PARAMETERS) {
    return null;
  }
  const phys = discoveryDirectory(workingDirectory);
  let cursor = phys;
  let gitDir: string | null = null;
  let commonDir: string | null = null;
  let repoRoot: string | null = null;
  while (true) {
    const dotGit = path.join(cursor, '.git');
    try {
      const st = lstatSync(dotGit);
      repoRoot = cursor;
      if (st.isDirectory()) {
        gitDir = dotGit;
        commonDir = dotGit;
      } else if (st.isFile()) {
        const raw = readFileSync(dotGit, 'utf8').trim();
        if (!raw.startsWith('gitdir:')) return null;
        const target = raw.slice('gitdir:'.length).trim();
        gitDir = path.isAbsolute(target) ? target : path.resolve(cursor, target);
        const commondirFile = path.join(gitDir, 'commondir');
        if (requireExists(commondirFile)) {
          const rel = readFileSync(commondirFile, 'utf8').trim();
          commonDir = path.isAbsolute(rel) ? rel : path.resolve(gitDir, rel);
        } else {
          commonDir = gitDir;
        }
      } else {
        return null;
      }
      break;
    } catch {
      const parent = path.dirname(cursor);
      if (parent === cursor) break;
      cursor = parent;
    }
  }
  const root = repoRoot ?? phys;
  const envStamp = [
    env.JUNO_TASK_ROOT ?? '',
    env.JUNO_CONTROLLER_BRANCH ?? '',
    env.JUNO_WORKSPACE_ROLE ?? '',
    env.JUNO_WORKSPACE_ENFORCEMENT ?? '',
    env.JUNO_CONTROL_EFFECTIVE_ROOT ?? '',
    env.JUNO_CONTROL_INVOCATION_ROOT ?? '',
    env.JUNO_CONTROL_INVOCATION_ROLE ?? '',
  ].join('\0');
  const gitStamps = gitDir && commonDir
    ? [
        statStamp(path.join(commonDir, 'config')),
        statStamp(path.join(gitDir, 'config.worktree')),
        statStamp(path.join(gitDir, 'HEAD')),
      ].join('|')
    : 'nogit';
  const cfgStamp = statStamp(path.join(root, '.juno_task', 'config.json'));
  const simpleInitStamp = statStamp(path.join(root, '.yylo-simple-init'));
  return `${envStamp}\n${gitStamps}\n${cfgStamp}\n${simpleInitStamp}`;
}

/** Invoke the installed shared resolver so wrappers, runners, and Node use one contract. */
export function resolveController(
  workingDirectory: string,
  operation: ControllerOperation = 'diagnostic',
  options: { ignoreEnvironmentAssertions?: boolean; trustedResolver?: boolean; env?: NodeJS.ProcessEnv } = {},
): ControllerResolution {
  const simpleHint = hasSimpleWorkspaceHint(workingDirectory);
  const trustedResolver = options.trustedResolver || simpleHint;
  const resolver = findResolver(workingDirectory, trustedResolver);
  if (!requireExists(resolver)) {
    if (simpleHint) throw new Error('Installed Simple workspace resolver is missing. Repair the CLI package explicitly; refusing local-script or controller fallback.');
    const currentRoot = path.resolve(workingDirectory);
    return {
      path: currentRoot,
      current_root: currentRoot,
      resolver: 'missing',
      source: 'current-root',
      expected_branch: null,
      actual_branch: null,
      role: 'unregistered',
      enforcement: 'off',
      operation,
      valid: false,
      diagnostics: ['controller resolver is not installed; workspace is unmanaged'],
    };
  }
  const env = buildChildProcessEnvironment(options.env ?? process.env);
  if (options.ignoreEnvironmentAssertions && !simpleHint) {
    delete env.JUNO_TASK_ROOT;
    delete env.JUNO_CONTROLLER_BRANCH;
    delete env.JUNO_WORKSPACE_ROLE;
  }
  const physCwd = discoveryDirectory(workingDirectory);
  const cacheKey = `${resolver}\0${physCwd}\0${operation}\0${Boolean(options.ignoreEnvironmentAssertions)}\0${simpleHint}`;
  const fingerprint = resolverCacheFingerprint(physCwd, env);
  if (fingerprint !== null) {
    const cached = controllerResolutionCache.get(cacheKey);
    if (cached && cached.fingerprint === fingerprint) {
      // Only reuse valid resolutions for controllers/tasks without dynamic sparse dirt checks.
      if (cached.value.valid && !cached.value.controller_workspace) {
        return { ...cached.value, diagnostics: [...cached.value.diagnostics] };
      }
    }
  }
  const output = execFileSync('python3', [resolver, '--cwd', workingDirectory, '--operation', operation], {
    cwd: workingDirectory,
    env,
    encoding: 'utf8',
    timeout: 15_000,
    maxBuffer: 1024 * 1024,
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  const parsed = JSON.parse(output) as ControllerResolution;
  if (fingerprint !== null && parsed.valid && !parsed.controller_workspace) {
    // Also verify the controller's own HEAD/config hasn't changed if controller != current_root
    if (path.resolve(parsed.path) === path.resolve(parsed.current_root)) {
      if (controllerResolutionCache.size > 64) controllerResolutionCache.clear();
      controllerResolutionCache.set(cacheKey, { fingerprint, value: parsed });
    }
  }
  return parsed;
}

export interface AutomaticProjectBootstrapPolicy {
  allowed: boolean;
  resolution: ControllerResolution;
  reason: 'controller' | 'resolver-missing' | 'non-controller-worktree' | 'sparse-controller-managed';
}

/**
 * Resolve whether implicit CLI startup may rewrite project-owned assets.
 *
 * The installed resolver is the single source of workspace identity. Startup
 * writes are allowed only in the exact resolved controller root. Task,
 * candidate, and integration-owner worktrees stay read-only until a user runs
 * an explicit scripts update command. Resolver failures are intentionally not
 * caught: invalid registration must stop startup before agent dispatch.
 */
export function resolveAutomaticProjectBootstrap(
  workingDirectory: string,
): AutomaticProjectBootstrapPolicy {
  // Persisted registration decides identity; environment is routing/assertion
  // only. A controller-context shell (the standard agent flow) carries
  // JUNO_WORKSPACE_ROLE into task worktrees, and asserting it there would
  // fatally misroute this read-only diagnostic before any command runs.
  const resolution = resolveController(workingDirectory, 'diagnostic', {
    ignoreEnvironmentAssertions: true,
  });
  if (resolution.resolver !== 'installed') {
    return { allowed: false, resolution, reason: 'resolver-missing' };
  }
  const controllerRoot = path.resolve(resolution.path);
  const currentRoot = path.resolve(resolution.current_root);
  if (resolution.role !== 'controller' || controllerRoot !== currentRoot) {
    return { allowed: false, resolution, reason: 'non-controller-worktree' };
  }
  // Sparse controllers are generation-pinned and verified by the resolver.
  // Implicit startup must not create an unexpected tracked/local expansion.
  if (resolution.controller_workspace?.passed) {
    return { allowed: false, resolution, reason: 'sparse-controller-managed' };
  }
  return { allowed: true, resolution, reason: 'controller' };
}

export function controllerEnvironment(
  workingDirectory: string,
  operation: ControllerOperation = 'orchestration',
): NodeJS.ProcessEnv {
  const resolution = resolveController(workingDirectory, operation);
  return buildChildProcessEnvironment(process.env, {
    JUNO_TASK_ROOT: resolution.path,
    JUNO_CONTROLLER_SOURCE: resolution.source,
    JUNO_WORKSPACE_ROLE: resolution.role,
  });
}
