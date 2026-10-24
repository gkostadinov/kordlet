"""A real older Node on PATH must not run an incompatible trusted check."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from swarmhub.worker import Worker


class InstalledRuntimeWorkerTests(unittest.TestCase):
    def test_real_node20_path_selects_existing_node24_for_trusted_worker_check(self):
        runtimes = Path.home() / '.nvm/versions/node'
        old = next(iter(sorted(runtimes.glob('v20.*/bin/node'))), None)
        new = next(iter(sorted(runtimes.glob('v24.*/bin/node'))), None)
        if old is None or new is None:
            self.skipTest('This real selection regression requires existing Node20 and Node24 installations')
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve(); repo = root / 'original'; repo.mkdir()
            def git(*args):
                return subprocess.run(['git', '-C', str(repo), *args], check=True, capture_output=True, text=True).stdout.strip()
            for args in (('init', '-b', 'main'), ('config', 'user.name', 'Runtime fixture'),
                         ('config', 'user.email', 'fixture@example.invalid')): git(*args)
            (repo / 'package.json').write_text(json.dumps({'name': 'runtime-fixture', 'version': '1.0.0', 'engines': {'node': '>=24 <25'}}))
            git('add', '.'); git('commit', '-m', 'Runtime fixture')
            base = git('rev-parse', 'HEAD')
            key = root / 'worker.key'; key.write_text('private-local-runtime-fixture-123456789'); key.chmod(0o600)
            command = ['node', '-e', "if (!process.versions.node.startsWith('24.')) process.exit(1)"]
            worker = Worker({'id': 'worker', 'machine': 'fixture', 'controller': 'http://127.0.0.1:1',
                'token_file': str(key), 'state_dir': str(root / 'worker-state'), 'harnesses': {},
                'runtime_preflight': {'enabled': True, 'search_known_roots': False, 'node_paths': [str(old), str(new)]},
                'projects': {'demo': {'root': str(repo), 'test_commands': [command]}}})
            job = {'id': 'job-runtime', 'run_id': 'run-runtime', 'project': 'demo', 'stage': 'test', 'attempt': 1,
                'lease_token': 'private-local-runtime-lease-123456789', 'workspace': {'base_commit': base, 'bundles': []},
                'project_config': {'test_commands': [command]}}
            with patch.dict(os.environ, {'PATH': str(old.parent) + os.pathsep + os.environ.get('PATH', '')}):
                # The old runtime is genuinely first on PATH, not a mocked probe.
                actual = subprocess.run(['node', '--version'], text=True, capture_output=True, check=True).stdout.strip()
                self.assertTrue(actual.startswith('v20.'), actual)
                result = worker.execute(job)
            self.assertTrue(result['ok'], result.get('summary'))
            self.assertEqual(result['data']['commands'][0]['returncode'], 0)
            self.assertTrue(result['data']['runtime']['versions']['node'].startswith('24.'))
            self.assertEqual(result['data']['git']['head'], base)
            self.assertEqual(git('status', '--porcelain'), '')
            self.assertNotIn(str(root), json.dumps(result['data']['runtime']))


if __name__ == '__main__': unittest.main()
