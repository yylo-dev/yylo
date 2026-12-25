#!/usr/bin/env python3
"""Actual built CLI invocation against three authenticated offline fixture packages.

The CLI bytes are shipped build output; old/new manifests are deliberately small
representative generations, not claims about a historical published tarball.
"""
import json
import os
import re
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import unittest

PACKAGE = Path(__file__).resolve().parents[4]
SCRIPTS = PACKAGE / 'src/templates/scripts'
sys.path.insert(0, str(SCRIPTS / 'tests'))
sys.path.insert(0, str(SCRIPTS))
sys.path.insert(0, str(PACKAGE / 'src/templates/maintenance'))
import controller_generation_migration as migration
from test_task_workspace import TaskWorkspaceFixture


def write(file, data):
    file.parent.mkdir(parents=True, exist_ok=True)
    file.write_bytes(data if isinstance(data, bytes) else migration.encoded(data))


def git(root, *args):
    return subprocess.check_output(['git', '-C', str(root), *args], text=True).strip()


class PublicGenerationDispatchTests(unittest.TestCase):
    def test_public_explicit_upgrade_task_start_and_noop_replay(self):
        fixture = TaskWorkspaceFixture()
        fixture._build_hermetic_fixture()
        self.addCleanup(fixture.tearDown)
        controller, root = fixture.controller, fixture.root
        env = {k: v for k, v in os.environ.items() if not k.startswith(('JUNO_', 'YYLO_', 'GIT_'))}
        env['PYTHONDONTWRITEBYTECODE'] = '1'
        # Retention belongs to this fixture, never the developer's live state.
        env['XDG_STATE_HOME'] = str(root / 'state')
        # Install dependencies from the actual packed package, offline and with
        # scripts disabled. Never borrow node_modules from another checkout.
        packed = subprocess.run(['npm', 'pack', '--ignore-scripts', '--json', '--pack-destination', str(root)],
                                cwd=PACKAGE, env=env, check=True, text=True, capture_output=True)
        artifact = root / json.loads(packed.stdout)[0]['filename']
        subprocess.run(['npm', 'install', '--offline', '--ignore-scripts', '--no-audit', '--no-fund',
                        '--prefix', str(root), str(artifact)], env=env, check=True, capture_output=True, text=True)
        board = (controller / '.juno_task/scripts/kanban.sh').read_bytes()
        version = json.loads((PACKAGE / 'package.json').read_text())['version']
        packages = []
        for label in ('previous', 'intermediate', 'candidate'):
            package = root / label
            write(package / 'package.json', {'name': '@yylo/cli', 'version': version, 'type': 'module',
                'yyloControllerGeneration': {'ordinaryDispatch': 'explicit-only-v1'},
                'dependencies': json.loads((PACKAGE / 'package.json').read_text())['dependencies']})
            for name in ('cli.mjs', 'yylo.sh', 'invocation-boundary.mjs'):
                write(package / 'dist/bin' / name, (PACKAGE / 'dist/bin' / name).read_bytes())
            shutil.copytree(PACKAGE / 'dist/templates/scripts', package / 'dist/templates/scripts',
                            ignore=shutil.ignore_patterns('__pycache__', 'tests'))
            shutil.copytree(PACKAGE / 'dist/templates/maintenance', package / 'dist/templates/maintenance',
                            ignore=shutil.ignore_patterns('__pycache__', 'tests'))
            if label == 'previous':
                runtime = package / 'dist/templates/scripts/task_workspace.py'
                runtime.write_bytes(runtime.read_bytes() + b'\n# representative previous runtime generation\n')
            write(package / 'dist/templates/scripts/kanban.sh', board)
            write(package / 'dist/templates/controller-agent/AGENTS.md', f'{label} guidance\n'.encode())
            assets = [{'source': 'scripts/' + file.name, 'destination': '.juno_task/scripts/' + file.name,
                       'type': 'script', 'installClass': 'script'}
                      for file in sorted((package / 'dist/templates/scripts').iterdir())
                      if file.is_file() and (file.suffix == '.py' or file.name == 'kanban.sh')]
            write(package / 'dist/templates/managed-assets.json', {
                'schemaVersion': 2, 'instructionBundle': {'schemaVersion': 'juno_instruction_bundle_declaration.v1', 'semanticVersion': '1.2.0'},
                'assets': assets, 'controllerOutputs': [{'source': 'controller-agent/AGENTS.md', 'destination': 'AGENTS.md', 'type': 'instruction'}]})
            tar = root / (label + '.tgz')
            with tarfile.open(tar, 'w:gz') as archive:
                for file in sorted(package.rglob('*')):
                    if file.is_file(): archive.add(file, arcname='package/' + file.relative_to(package).as_posix(), recursive=False)
            evidence = {'root': str(package), 'artifact': str(tar), 'sha256': migration.digest(tar.read_bytes())}
            write(package / '.yylo-generation-evidence.json', evidence)
            packages.append(evidence)
        previous, intermediate, candidate = packages
        old = migration.authenticate(previous)
        inventory = {'schemaVersion': 1, 'packageName': '@yylo/cli', 'packageVersion': version, 'assets': {}}
        for relative, item in migration.assets(old).items():
            write(controller / relative, item['data'])
            digest = migration.digest(item['data'])
            inventory['assets'][relative] = {'type': item['type'], 'templateVersion': version, 'sourceSha256': digest, 'installedSha256': digest}
        (controller / '.juno_task/scripts/kanban.sh').chmod(0o755)
        write(controller / migration.INVENTORY, inventory)
        write(controller / migration.IDENTITY, migration.runtime_identity(old))
        git(controller, 'config', '--local', 'juno.controller.branch', 'refs/heads/controller')
        git(controller, 'config', '--worktree', 'juno.controller.runtimeExecutable', old['executable'])
        git(controller, 'config', '--worktree', 'juno.controller.runtimeVersion', version)
        git(controller, 'add', '.juno_task/managed-assets.json')
        git(controller, 'commit', '-m', 'fixture exact previous installed generation')
        write(controller / 's1034-out.txt', b'preserved unrelated output\x00')
        target = git(controller, 'rev-parse', 'product')
        executable = str(Path(candidate['root']) / 'dist/bin/cli.mjs')

        def invoke(*args, cli=executable):
            result = subprocess.run(['node', cli, *args], cwd=controller, env=env,
                                    capture_output=True, text=True, timeout=120)
            self.assertEqual(result.returncode, 0, result.stdout[-4000:] + result.stderr[-4000:])
            rows = [json.loads(line) for line in result.stdout.splitlines() if line.startswith('{')]
            return rows[-1] if rows else None

        subprocess.run([sys.executable, '-m', 'venv', '--without-pip', str(controller / '.venv_juno')], check=True, env=env)
        with (controller / '.gitignore').open('a') as out: out.write('/.venv_juno/\n')
        git(controller, 'add', '.gitignore'); git(controller, 'commit', '-m', 'isolated fixture interpreter')
        workflow_path = '.juno_task/config/worktree-hydration.yaml'
        write(fixture.repository / workflow_path, {'schema_version': 'v1', 'workflow_id': 'active-pin-hydration',
            'workflow_class': 'task_hydration', 'steps': [{'id': 'ready', 'name': 'Offline hydration',
                'probe': ['true'], 'command': ['true'], 'timeout_seconds': 30, 'fail_workflow': True,
                'non_interactive': True, 'network': False, 'sensitive': False, 'outputs': []}]})
        git(fixture.repository, 'add', workflow_path)
        runtime_paths = ['.juno_task/scripts/task_workspace.py', 'juno-code/src/templates/scripts/task_workspace.py']
        old_bytes = (Path(previous['root']) / 'dist/templates/scripts/task_workspace.py').read_bytes()
        for relative in runtime_paths: write(fixture.repository / relative, old_bytes)
        git(fixture.repository, 'add', *runtime_paths)
        git(fixture.repository, 'commit', '-m', 'previous source runtime fixture')
        invoke('scripts', 'generation', 'upgrade', cli=str(Path(previous['root']) / 'dist/bin/cli.mjs'))
        active = invoke('task', 'start', 'Y', cli=str(Path(previous['root']) / 'dist/bin/cli.mjs'))
        self.assertEqual(active['state'], 'WORKING')
        self.assertEqual(active['hydration']['status'], 'passed')
        active_record = json.loads((controller / migration.STATE).read_text())['tasks']['Y']
        # Explicit upgrade retains the authenticated package outside its mutable install.
        # Pin identity must survive upgrade exactly, including retained paths.
        retained_previous = json.loads((controller / migration.CURRENT).read_text())['candidate']
        self.assertEqual(retained_previous['sha256'], previous['sha256'])
        self.assertTrue(Path(retained_previous['root']).is_relative_to(root / 'state'))
        self.assertNotEqual(retained_previous['root'], previous['root'])
        self.assertEqual(migration.authenticate(retained_previous)['files'], old['files'])
        invoke('scripts', 'generation', 'upgrade', cli=str(Path(intermediate['root']) / 'dist/bin/cli.mjs'))
        for relative in runtime_paths: write(fixture.repository / relative, (SCRIPTS / 'task_workspace.py').read_bytes())
        git(fixture.repository, 'add', *runtime_paths)
        git(fixture.repository, 'commit', '-m', 'candidate source runtime fixture')
        target = git(controller, 'rev-parse', 'product')
        before = (controller / migration.INVENTORY).read_bytes()
        doctor = invoke('scripts', 'generation', 'doctor')
        self.assertEqual(doctor['disposition'], 'migration_required')
        self.assertNotIn('before', doctor)
        self.assertEqual((controller / migration.INVENTORY).read_bytes(), before)
        marker_before = (controller / migration.CURRENT).read_bytes()
        ordinary = subprocess.run(['node', executable, 'pi', '-f', 'missing-pre-upgrade-prompt.txt'],
                                  cwd=controller, env=env, capture_output=True, text=True, timeout=120)
        self.assertNotEqual(ordinary.returncode, 0)  # Missing input never launches a provider.
        self.assertIn('Using retained controller runtime:', ordinary.stderr)
        self.assertEqual((controller / migration.CURRENT).read_bytes(), marker_before)
        self.assertEqual((controller / migration.INVENTORY).read_bytes(), before)
        # The helper runs directly, while cc crosses a retained-runtime hop.
        # Both must see the same shell. Stop at argument validation before any
        # provider can be called and keep all session state in this fixture.
        metadata = root / 'test-cc'
        shell_env = {
            'PATH': env['PATH'], 'HOME': str(root), 'XDG_STATE_HOME': env['XDG_STATE_HOME'],
            'YYLO_SESSION_METADATA_DIRECTORY': str(metadata), 'NO_COLOR': '1',
        }
        scope = json.loads(subprocess.check_output(
            ['node', executable, 'continue-scope', '--json'], cwd=controller, env=shell_env, timeout=60))
        self.assertEqual(scope['scopeSource'], 'project+shell_lineage')
        now = time.strftime('%Y-%m-%dT%H:%M:%S.000Z', time.gmtime())
        write(metadata / 'session_continuity.v2.json', {'version': 2, 'scopes': {scope['fullHash']: {
            'source': scope['scopeSource'], 'createdAt': now, 'lastUsedAt': now, 'pinned': False,
            'settings': {'version': 1, 'subagent': 'pi'}, 'active': 'main',
            'branches': {'main': {'session_id': 'retained-test-session', 'parent': None, 'updated_at': now}},
        }}})
        cc = subprocess.run(['bash', str(Path(candidate['root']) / 'dist/bin/yylo.sh'),
                             'cc', '-p', 'isolated test', '-i', 'invalid'],
                            cwd=controller, env=shell_env, capture_output=True, text=True, timeout=60)
        self.assertNotEqual(cc.returncode, 0)
        self.assertIn('Using retained controller runtime:', cc.stderr)
        self.assertNotIn('No previous session found', cc.stdout + cc.stderr)
        self.assertIn('Max iterations must be a valid number', cc.stdout + cc.stderr)
        # Missing historical packages must not block a new explicit upgrade
        # or an unrelated new task. The active package remains available.
        # Preserve and restore fixture bytes so subsequent continuation checks
        # still prove exact retained-runtime dispatch.
        missing = [Path(retained_previous[key]) for key in ('root', 'artifact')]
        saved = [path.with_name(path.name + '.preserved') for path in missing]
        for path, backup in zip(missing, saved):
            path.rename(backup)
        try:
            self.assertEqual(invoke('scripts', 'generation', 'doctor')['disposition'], 'migration_required')
            self.assertEqual(invoke('scripts', 'generation', 'upgrade')['disposition'], 'ready')
            self.assertEqual(invoke('scripts', 'generation', 'upgrade')['disposition'], 'ready')
            started = invoke('task', 'start', 'X')
            refused = subprocess.run(['node', executable, 'task', 'lease-heartbeat', 'Y',
                                      '--lease-token', active['lease_token']],
                                     cwd=controller, env=env, capture_output=True, text=True, timeout=120)
            self.assertNotEqual(refused.returncode, 0)
            self.assertIn('task=Y', refused.stderr)
            self.assertIn(retained_previous['sha256'], refused.stderr)
        finally:
            for path, backup in zip(missing, saved):
                backup.rename(path)
        self.assertEqual(started['state'], 'WORKING')
        self.assertTrue((controller / migration.CURRENT).is_file())
        self.assertEqual((controller / 'AGENTS.md').read_bytes(), b'candidate guidance\n')
        self.assertEqual(json.loads((controller / migration.STATE).read_text())['tasks']['Y'], active_record)
        pin = migration.pinned_task_runtime(controller, 'Y')
        self.assertTrue(pin.get('pinned') or pin.get('retained_pin'))
        self.assertEqual(json.loads((controller / migration.CURRENT).read_text())['active_pins']['Y']['generation'], retained_previous)
        invoke('task', 'lease-heartbeat', 'Y', '--lease-token', active['lease_token'])
        fixture.commit_task('Y', 'src/pinned.txt')
        self.assertEqual(invoke('task', 'finish', 'Y', '--lease-token', active['lease_token'])['state'], 'QUEUED')
        marker = (controller / migration.CURRENT).read_bytes()
        self.assertEqual(invoke('scripts', 'generation', 'doctor')['disposition'], 'ready')
        # Measure public wrapper and exact active entry independently. The shim
        # records engine invocations without changing their bytes or outcomes.
        trace = root / 'observation-python.jsonl'
        shim = root / 'trace-bin/python3'
        write(shim, (f'#!{sys.executable}\nimport json, os, sys\n'
                     f'with open({str(trace)!r}, "a") as out: out.write(json.dumps(sys.argv[1:]) + "\\n")\n'
                     f'os.execv({sys.executable!r}, [{sys.executable!r}, *sys.argv[1:]])\n').encode())
        shim.chmod(0o755)
        # The shell wrapper puts its selected Node directory first on PATH.
        # Keep that directory instrumented too, rather than silently losing counts.
        (shim.parent / 'node').symlink_to(shutil.which('node'))
        original_path = env['PATH']
        env['PATH'] = str(shim.parent) + os.pathsep + original_path
        selected = json.loads((controller / migration.CURRENT).read_text())['candidate']
        active_cli = str(Path(selected['root']) / 'dist/bin/cli.mjs')
        evidence_path = Path(candidate['root']) / '.yylo-generation-evidence.json'
        evidence_bytes = evidence_path.read_bytes()
        evidence_path.unlink()  # Mutable global candidate evidence is absent.
        observations = []
        try:
            for label, prefix in [('wrapper', ['bash', str(Path(candidate['root']) / 'dist/bin/yylo.sh')]),
                                  ('active-entry', ['node', active_cli])]:
                trace.write_text('')
                began = time.monotonic()
                result = subprocess.run([*prefix, 'task', 'status', 'X', '--format', 'json'],
                    cwd=controller, env=env, capture_output=True, text=True, timeout=120)
                elapsed = time.monotonic() - began
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                payload = json.loads(result.stdout)['data']
                observations.append({key: payload[key] for key in ('task_id', 'state', 'base_sha', 'tip_sha', 'worktree')})
                calls = [json.loads(line) for line in trace.read_text().splitlines()]
                maintenance = [args for args in calls if any(value in ('plan', 'repair-plan', 'discover') for value in args)]
                self.assertTrue(calls, 'Python operation instrumentation must be active')
                self.assertEqual(maintenance, [])
                print(json.dumps({'fixture': label, 'wall_seconds': elapsed,
                                  'python_calls': len(calls), 'candidate_plan_discovery_calls': len(maintenance)}))
            self.assertEqual(observations[0], observations[1])
            write(evidence_path, evidence_bytes)
            trace.write_text('')
            began = time.monotonic()
            self.assertEqual(invoke('scripts', 'generation', 'doctor')['disposition'], 'ready')
            elapsed = time.monotonic() - began
            calls = [json.loads(line) for line in trace.read_text().splitlines()]
            maintenance = [args for args in calls if 'plan' in args or 'discover' in args]
            self.assertTrue(maintenance, 'explicit doctor must retain candidate assessment')
            print(json.dumps({'fixture': 'explicit-doctor', 'wall_seconds': elapsed,
                              'python_calls': len(calls), 'candidate_plan_discovery_calls': len(maintenance)}))
        finally:
            write(evidence_path, evidence_bytes)
            env['PATH'] = original_path
        self.assertEqual((controller / migration.CURRENT).read_bytes(), marker)
        self.assertEqual((controller / 's1034-out.txt').read_bytes(), b'preserved unrelated output\x00')
        self.assertEqual(git(controller, 'rev-parse', 'product'), target)
        # Unsupported candidate still dispatches the *old executable*, not old
        # scripts under the incompatible caller. Nested shared readers must work.
        unsupported = root / 'unsupported'
        shutil.copytree(Path(candidate['root']), unsupported)
        declaration = unsupported / 'dist/templates/managed-assets.json'
        value = json.loads(declaration.read_text())
        value['instructionBundle']['semanticVersion'] = '99.0.0'
        write(declaration, value)
        bad_tar = root / 'unsupported.tgz'
        with tarfile.open(bad_tar, 'w:gz') as archive:
            for file in sorted(unsupported.rglob('*')):
                if file.is_file() and file.name != '.yylo-generation-evidence.json':
                    archive.add(file, arcname='package/' + file.relative_to(unsupported).as_posix(), recursive=False)
        write(unsupported / '.yylo-generation-evidence.json', {'root': str(unsupported), 'artifact': str(bad_tar),
                                                              'sha256': migration.digest(bad_tar.read_bytes())})
        self.assertEqual(invoke('task', 'start', 'Z', cli=str(unsupported / 'dist/bin/cli.mjs'))['state'], 'WORKING')
        self.assertEqual((controller / migration.CURRENT).read_bytes(), marker)
        self.assertEqual((controller / 'AGENTS.md').read_bytes(), b'candidate guidance\n')
        relative = subprocess.run(['node', str(unsupported / 'dist/bin/cli.mjs'), 'pi',
            '-w', os.path.relpath(controller, root), '-f', 'missing-relative-prompt.txt'],
            cwd=root, env=env, capture_output=True, text=True, timeout=120)
        self.assertNotEqual(relative.returncode, 0)  # Missing input must never launch a model.
        self.assertIn('Using retained controller runtime:', relative.stderr)
        clean_stderr = re.sub(r'\x1b\[[0-9;]*m', '', relative.stderr)
        self.assertIn('Working directory: ' + str(root), [line.strip() for line in clean_stderr.splitlines()])
        self.assertNotIn(str(controller / controller.name), relative.stderr)
        for prefix in (['-s', 'pi', '-p', 'hello'], ['--execution-envelope', 'pi']):
            variant = subprocess.run(['node', str(unsupported / 'dist/bin/cli.mjs'), *prefix,
                '-w', os.path.relpath(controller, root), '-f', 'missing-relative-prompt.txt'],
                cwd=root, env=env, capture_output=True, text=True, timeout=120)
            self.assertNotEqual(variant.returncode, 0)
            self.assertIn('Using retained controller runtime:', variant.stderr)
        failed = []
        for cli in (executable, str(unsupported / 'dist/bin/cli.mjs')):
            failed.append(subprocess.run(['node', cli, 'task', 'start', 'MISSING'], cwd=controller, env=env,
                                         capture_output=True, text=True, timeout=120))
        self.assertNotEqual(failed[0].returncode, 0)
        self.assertEqual(failed[1].returncode, failed[0].returncode)
        self.assertIn(failed[0].stdout, failed[1].stdout)
        self.assertIn(failed[0].stderr, failed[1].stderr)
        self.assertEqual((controller / migration.CURRENT).read_bytes(), marker)


if __name__ == '__main__': unittest.main()
