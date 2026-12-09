import { spawn } from 'node:child_process';
import path from 'node:path';
import fs from 'fs-extra';
import { Command } from 'commander';
import { routeControlPlane } from '../../utils/control-plane-router.js';
import { addMachineOutputOptions, invokeMachineAwareChild, resolveMachineOutput } from '../machine-output.js';

export type MergeOperation = 'status' | 'land' | 'project' | 'cleanup';
export type MergeInvoker = (
  operation: MergeOperation,
  taskId?: string,
  extraArgs?: string[],
) => Promise<void>;

export function mergeControlOperation(operation: MergeOperation): 'kanban' | 'orchestration' {
  return operation === 'status' ? 'kanban' : 'orchestration';
}
export async function invokeMergeAtController(
  operation: MergeOperation,
  controllerRoot: string,
  env: NodeJS.ProcessEnv,
  taskId?: string,
  extraArgs: string[] = [],
): Promise<void> {
  const script = path.join(controllerRoot, '.juno_task', 'scripts', 'merge_queue.py');
  if (!(await fs.pathExists(script))) {
    throw new Error('Missing managed native Git delivery adapter. Run `yy scripts update` and retry.');
  }
  const args = [script, operation, ...(taskId ? [taskId] : []), ...extraArgs];
  const machine = resolveMachineOutput(process.argv.slice(2), { jsonFlag: true });
  if (machine) {
    const { exitCode } = await invokeMachineAwareChild({
      executable: 'python3', args, cwd: controllerRoot, env,
      command: `merge.${operation}`, machine,
    });
    if (exitCode !== 0) process.exitCode = exitCode;
    return;
  }
  const exitCode = await new Promise<number>((resolve, reject) => {
    const child = spawn('python3', args, {
      cwd: controllerRoot,
      env,
      stdio: ['inherit', 'inherit', 'inherit'],
    });
    child.once('error', reject);
    child.once('close', (code, signal) => {
      if (signal) reject(new Error(`Native Git delivery terminated by signal ${signal}`));
      else resolve(code ?? 1);
    });
  });
  if (exitCode !== 0) process.exitCode = exitCode;
}

export async function invokeMerge(
  operation: MergeOperation,
  taskId?: string,
  extraArgs: string[] = [],
): Promise<void> {
  const route = routeControlPlane(process.cwd(), mergeControlOperation(operation));
  await invokeMergeAtController(operation, route.controllerRoot, route.env, taskId, extraArgs);
}

export function configureMergeCommand(
  program: Command,
  invoke: MergeInvoker = invokeMerge,
): void {
  const merge = addMachineOutputOptions(program.command('merge')
    .description('Land one task with native Git and atomically project lifecycle truth to Ledger, or inspect delivered worktrees'));

  merge.command('status')
    .description('Read-only status for independently landable tasks')
    .argument('[task-id]', 'Optional task to inspect')
    .action((taskId?: string) => taskId ? invoke('status', taskId) : invoke('status'));

  merge.command('land')
    .description('Compose and land one task, then project Ledger status; never runs tests, reviews, or models')
    .argument('<task-id>', 'Queued task with one immutable source commit')
    .option('--candidate <sha>', 'Explicit manually resolved candidate commit')
    .option('--expected-target <sha>', 'Target observed when the explicit candidate was composed')
    .action((taskId: string, options: { candidate?: string; expectedTarget?: string }) => {
      if ((options.candidate === undefined) !== (options.expectedTarget === undefined)) {
        throw new Error('--candidate and --expected-target must be supplied together');
      }
      const args = options.candidate
        ? ['--candidate', options.candidate, '--expected-target', options.expectedTarget!]
        : [];
      return invoke('land', taskId, args);
    });

  merge.command('cleanup')
    .usage('(<task-id> | --all) [--dry-run | --apply]')
    .description('Choose one task or --all. Preview by default. Apply rechecks delivery and ownership per task.')
    .addHelpText('after', `
Examples
  yy merge cleanup TASK_ID --dry-run
  yy merge cleanup --all --dry-run
  yy merge cleanup TASK_ID --apply
  yy merge cleanup --all --apply

Use --apply only with cleanup authority for the selected scope. Review skips,
unmatched paths and estimated reclaimable bytes. Bulk results can be partial.
Automatic removal uses cleanup.after_merge (default false).
Initialized submodules are skipped by default. Set cleanup.submodules.policy
to preserve_then_remove to archive supported clean private modules under
the common Git directory. Keep the reported archive and restore.json.
Never force removal of skipped worktrees.`)
    .argument('[task-id]', 'Merged task to inspect')
    .option('--all', 'Reconcile registered task and candidate worktrees')
    .option('--dry-run', 'Preview only (default)')
    .option('--apply', 'Remove eligible worktrees, preserving branches and evidence')
    .action((taskId: string | undefined, options: { all?: boolean; apply?: boolean; dryRun?: boolean }) => {
      if (options.apply && options.dryRun) throw new Error('--apply and --dry-run are mutually exclusive');
      if (Boolean(taskId) === Boolean(options.all) || taskId?.startsWith('-')) {
        throw new Error('Specify exactly one task ID or --all');
      }
      return invoke('cleanup', taskId ?? '--all', [options.apply ? '--apply' : '--dry-run']);
    });

  merge.command('project')
    .description('Retry or repair Ledger projection for an already integrated Git result')
    .argument('<task-id>', 'Task whose source ancestry is already in the target')
    .action((taskId: string) => invoke('project', taskId));
}
